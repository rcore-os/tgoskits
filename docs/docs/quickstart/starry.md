---
sidebar_position: 2
sidebar_label: "Starry"
title: "Starry 快速上手"
---

# Starry 快速上手

先完成[环境准备](./overview.md)，并确认当前目录是 TGOSKits 仓库根目录（其中包含 `Cargo.toml` 和 `.cargo/config.toml`）。本页以下命令都在仓库根目录执行。

Starry 通过板卡配置确定目标架构、平台 feature 和运行参数。`cargo starry config ls` 列出配置名称，`cargo starry defconfig BOARD_NAME` 将选中配置写入默认构建配置和命令快照，后续 `build`、`qemu`、`uboot` 或 `board` 命令沿用该配置。

```mermaid
flowchart LR
  A[cargo starry config ls] --> B[cargo starry defconfig board]
  B --> C[cargo starry qemu / build / board]
  C --> D{单次启动通过?}
  D -- 是 --> E[测试套件]
  D -- 否 --> F[检查环境 / rootfs / 板卡连接]
  F --> A
```

## 1. 选择板卡配置

先查看仓库当前支持的 Starry 板卡配置：

```bash
cargo starry config ls
```

输出中的名称可以直接传给 `defconfig`：

```bash
cargo starry defconfig qemu-riscv64
```

完成 `defconfig` 后，后续命令通常不需要再重复传 `--config`、`--target` 或 `--arch`。`quick-start` 是旧的便捷入口，后续会废弃；新的快速上手路径请使用 `config ls`、`defconfig` 和常规 `cargo starry` 子命令。

### 1.1 手动构建工具检查（Ubuntu / WSL）

使用预构建容器时可以跳过本节。直接在 Ubuntu 或 WSL 中构建时，按目标选择检查所需工具。

**QEMU 预设**

QEMU 预设（如 `qemu-riscv64`）构建时会把 ELF 转成 `.bin`，需要 `rust-objcopy`：

```bash
rust-objcopy --version
```

`rust-toolchain.toml` 已声明 `llvm-tools` 组件，进入仓库目录时 rustup 会自动安装。若 `rust-objcopy` 仍不可用，执行 `rustup component add llvm-tools` 和 `cargo install cargo-binutils --locked`。

**LicheeRV-Nano-SG2002 等声明了 `fit_its` 的板卡预设**

这些预设构建时会生成 FIT 镜像，需要 `mkimage` 和 `dtc`。`mkimage -f` 生成 FIT 时会调用 `dtc`，两者都要安装：

```bash
sudo apt install -y u-boot-tools device-tree-compiler
mkimage -V
dtc --version
```

`riscv64-linux-musl-gcc` 不是 `cargo starry build` 的必需工具，本页的 QEMU 和 SG2002 构建都不需要它；只有进行本机交叉编译 C 应用或 `cargo starry perf` 等额外场景时才需要准备 RISC-V musl 工具链，或改用预构建容器。

不要用 `sudo` 运行 `cargo starry` 命令。

## 2. QEMU 快速启动

Starry 的 QEMU 启动需要两部分产物：

- **rootfs**：用户态使用的根文件系统镜像。`cargo starry rootfs --arch <arch>` 会下载并准备默认的 Alpine rootfs；`cargo starry qemu` 在缺少 rootfs 时会自动准备，因此通常不需要单独执行它。
- **内核镜像**：`cargo starry build` 编译 Starry 内核。`cargo starry qemu` 也会自动构建，只有在需要单独检查构建结果时才显式执行 `build`。

因此最简单的启动路径是 `cargo starry defconfig <预设>` 加 `cargo starry qemu`；想观察每一步时，再按下文的分步命令依次执行 `rootfs`、`build`、`qemu`。

启动成功时，串口会先输出内核日志，随后出现 shell 提示符 `root@starry:~#`，此时已进入系统，可以输入 `ls` 等命令。按 `Ctrl+A`、松开后再按 `x` 可以退出 QEMU 回到终端；`Ctrl+A` 后按 `h` 查看快捷键。

### 2.1 RISC-V 64

`qemu-riscv64` 使用 RISC-V 64 target，并在启动时准备对应架构的 rootfs。

```bash
cargo starry defconfig qemu-riscv64
cargo starry qemu
```

或显式分步执行：

```bash
cargo starry defconfig qemu-riscv64
cargo starry rootfs --arch riscv64
cargo starry build
cargo starry qemu
```

### 2.2 AArch64

`qemu-aarch64` 使用 AArch64 target，并在启动时准备对应架构的 rootfs。

```bash
cargo starry defconfig qemu-aarch64
cargo starry qemu
```

分步执行：

```bash
cargo starry defconfig qemu-aarch64
cargo starry rootfs --arch aarch64
cargo starry build
cargo starry qemu
```

### 2.3 x86_64

`qemu-x86_64` 使用 x86_64 target 和 PC 类 QEMU 平台配置。

```bash
cargo starry defconfig qemu-x86_64
cargo starry qemu
```

分步执行：

```bash
cargo starry defconfig qemu-x86_64
cargo starry rootfs --arch x86_64
cargo starry build
cargo starry qemu
```

### 2.4 LoongArch64

`qemu-loongarch64` 使用 LoongArch64 target，运行环境需要提供标准 `qemu-system-loongarch64`；这与 Axvisor 需要专用 QEMU-LVZ 的路径不同。
```bash
cargo starry defconfig qemu-loongarch64
cargo starry qemu
```

分步执行：

```bash
cargo starry defconfig qemu-loongarch64
cargo starry rootfs --arch loongarch64
cargo starry build
cargo starry qemu
```

> `starry rootfs` 当前使用 `--arch`，不是 `--target`。  
> `starry qemu` 的 `--target` 可接受完整 target triple，也可接受简写架构名。

### 2.5 离线启动

如果 `cargo starry qemu` 在同步镜像索引或下载 rootfs 时提示 `failed to request`，可以先在能访问 GitHub 的机器上准备同架构镜像。以 RISC-V 64 为例，在已配置好工具链的 TGOSKits 仓库根目录执行以下命令，等待 `rootfs ready at` 输出镜像路径。

```bash
cargo starry rootfs --arch riscv64
```

将该路径下已解压的 `rootfs-riscv64-alpine.img` 复制到离线机器的仓库根目录。离线机器需要提前装好 QEMU、工具链和构建依赖。选好相同架构的预设后，使用带目录前缀的路径启动。

```bash
cargo starry defconfig qemu-riscv64
cargo starry qemu --rootfs ./rootfs-riscv64-alpine.img --rootfs-write-policy discard
```

保留文件名前的 `./`。单独传文件名或 `alpine` 会按[托管镜像](../rootfs/overview.md)解析，仍需访问镜像索引。自备镜像应放在 `target/axbuild/rootfs` 和自定义的 `TGOS_IMAGE_EXTRACT_DIR` 之外。`discard` 将本次写入留在临时快照中，省略该选项时，显式指定的镜像会保留客户机写入。

## 3. 开发板快速启动

开发板路径复用 `cargo starry defconfig BOARD_NAME` 选择构建配置，但 rootfs 来源、镜像传输方式和启动固件由具体硬件决定。以下三种板卡分别覆盖 LoongArch64 SATA、RISC-V SD 卡和 ostool-server 管理路径，不能互换 U-Boot 地址或根设备参数。

### 3.1 Loongson 2K1000

2K1000 使用 LoongArch64 动态平台路径，target 为 `loongarch64-unknown-none-softfloat`。U-Boot 通过 `go` 启动内核并传入 FDT，Starry 从板载 SATA SSD 的 ext4 分区挂载 rootfs。

#### 3.1.1 实现组件

LS2K1000 启动链路由早期引导、动态平台、中断控制器、设备发现和文件系统组件共同组成。下表把用户可见的串口、存储、网络和 rootfs 能力映射到对应 crate 与实现位置，便于按故障阶段定位代码。

| 类型 | crates | feature 或实现位置 | 作用 |
| --- | --- | --- | --- |
| 早期启动 | `someboot` | `boot/someboot/src/arch/loongarch64/` | 解析 U-Boot 传入的 FDT，建立页表并启动 SMP |
| CPU 与动态平台 | `ax-cpu`、`axplat-dyn`、`ax-plat` | `components/arch/ax-cpu/src/arch/loongarch64/`、`platforms/axplat-dyn/` | 提供 LoongArch64 上下文、陷阱和动态平台接口 |
| 中断控制器 | `loongarch-intc-driver`、`somehal`、`rdif-intc`、`irq-framework` | `drivers/intc/loongarch-intc-driver/`；`platforms/common/somehal/src/arch/loongarch64/` | OS 无关 crate 驱动 EIOINTC、PCH-PIC 与 LIOINTC；`somehal` 负责 FDT/ACPI、映射、domain、注册和级联 |
| 驱动发现 | `rdrive`、`ax-driver` | `drivers/ax-driver/` | 根据 FDT 探测并注册板载设备 |
| 虚拟地址布局 | `someboot`、`axplat-dyn`、`starry` | CPUCFG `VALEN`、`VirtualAddressSpaceLayout`、`UserVirtualAddressLayout` | 启动时按硬件位宽发布 canonical lower/upper half；每个 Starry MM 固化裁剪后的 Linux 风格 `TASK_SIZE`，不使用板卡 feature |
| 串口 | `ax-driver`、`some-serial`、`rdif-serial` | `ax-driver` feature `serial`；`drivers/ax-driver/src/serial/ns16550.rs` | 驱动 NS16550，并注册运行期 `ttyS0` |
| RTC | `ax-driver` | `ax-driver` feature `rtc`；`drivers/ax-driver/src/time/loongson.rs` | 探测 `loongson,ls2k1000-rtc` |
| SATA | `ax-driver`、`dma-api`、`rdif-block` | `ax-driver` feature `ls2k1000-ahci`；`drivers/ax-driver/src/block/ahci/` | 通过 IRQ 驱动的单槽硬件队列向文件系统提供 block device |
| 网络 | `ax-driver`、`rd-net`、`ax-net` | `ax-driver` feature `ls2k1000-gmac`；`drivers/ax-driver/src/net/loongson_gmac.rs` | 驱动板载 GMAC 并注册 `eth0` |
| 根文件系统 | `ax-fs-ng`、`rsext4` | — | 扫描 SATA 分区并挂载 ext4 rootfs |

板卡构建选择 `--preset ls2k1000`，静态配方位于 `tools/axbuild/src/starry/config/presets/ls2k1000.rs`。LS2K1000 AHCI 的 FDT/MMIO、寄存器状态机、owned-DMA 队列和最小 IRQ top-half 位于 `drivers/ax-driver/src/block/ahci/`。EIOINTC、PCH-PIC 与 LIOINTC 的寄存器核心位于 `loongarch-intc-driver`，`somehal` 只保留平台 glue；GMAC、RTC 和 NS16550 的 FDT 适配也位于 `ax-driver`。

#### 3.1.2 构建镜像

先选择 2K1000 配置并构建：

```bash
cargo starry defconfig ls2k1000
cargo starry build
```


也可以不修改默认配置，直接通过 `--preset` 选择内置构建预设：
```bash
cargo starry build \
  --preset ls2k1000
```

`ls2k1000.toml` 中的 `loongarch64-unknown-none-softfloat` 是 Starry 用于选择架构和平台配置的逻辑 target。实际构建时，`axbuild` 会将它映射到 `tools/targets/std/pie/loongarch64-unknown-linux-musl.json`，因此默认 release 产物位于 `target/loongarch64-unknown-linux-musl/release/`。该目录包含 `starry` ELF 和 `starry.bin`，U-Boot/TFTP 使用其中的 `starry.bin`。

实板启动前还需要准备：

- 可用的 U-Boot 网络和 TFTP 服务；
- 板载 SATA SSD 上可由 Starry 挂载的 ext4 rootfs；
- 串口终端，用于查看启动日志并进入 Starry shell。

当前配置没有写死 `root=` 参数。已验证的磁盘布局中只有一个受支持的 ext4 分区，`ax-fs-ng` 会扫描 AHCI 设备和分区表后自动选择它作为根文件系统。如果磁盘上存在多个可用文件系统分区，应显式整理根设备选择，不能依赖“唯一分区”规则。

#### 3.1.3 网络引导

先把生成的 `starry.bin` 放到 TFTP 根目录。下面的 IP 地址是示例，应按本地网络修改：

```console
setenv ipaddr 192.168.99.20
setenv serverip 192.168.99.10
setenv netmask 255.255.255.0
```

[PR #1368](https://github.com/rcore-os/tgoskits/pull/1368) 实板验证使用下面的镜像和 FDT 地址。换用不同 U-Boot 或内存布局时，应先确认地址不会覆盖 U-Boot、FDT、内核或其它保留内存：

```console
setenv loadaddr 0x9000000098000000
setenv fdt_addr 0x900000000a000000
```

在 U-Boot 命令行中，可以一次性保存下面的启动脚本：

```console
setenv starry_fdt_addr 'fdt addr ${fdtcontroladdr}'
setenv starry_fdt_size 'fdt header get fdt_size totalsize'
setenv starry_fdt_move 'fdt move ${fdtcontroladdr} ${fdt_addr} ${fdt_size}'
setenv starry_fdt_select 'fdt addr ${fdt_addr}'

setenv starry_load_tftp 'tftpboot ${loadaddr} starry.bin'

setenv starry_hdr_entry 'setexpr hdr ${loadaddr} + 0x8'
setenv starry_read_entry 'setexpr.l kentry *0x${hdr}'
setenv starry_hdr_load 'setexpr hdr ${loadaddr} + 0x18'
setenv starry_read_load 'setexpr.l kload *0x${hdr}'
setenv starry_calc_off 'setexpr off ${kentry} - ${kload}'
setenv starry_calc_entry 'setexpr entry ${loadaddr} + ${off}'
setenv starry_print_entry 'printenv kentry kload off entry'

setenv starry_go 'go ${entry} ${fdt_addr}'
setenv boot_starry 'run starry_fdt_addr starry_fdt_size starry_fdt_move starry_fdt_select starry_load_tftp starry_hdr_entry starry_read_entry starry_hdr_load starry_read_load starry_calc_off starry_calc_entry starry_print_entry starry_go'
saveenv
```

之后每次启动执行：

```console
run boot_starry
```

仓库提供 JL-LSGD2K10（LS2K1000）板卡配置和 Starry tests/system。写盘测试会复用 Linux ext4 rootfs，因此测试前后都必须正常启动 Linux，确认能够进入 shell 且没有 `UNEXPECTED INCONSISTENCY`、目录损坏或要求人工 fsck 的错误。先取得串口会话并检查 Linux：

```bash
cargo xtask board connect -b JL-LSGD2K10
```

然后运行启动与真实 AHCI IRQ 写测：

```bash
cargo xtask starry test board --board jl-lsgd2k10
(
  set -e
  TG_BENCH_BOARD_ID_FILE="$(mktemp)"
  export TG_BENCH_BOARD_ID_FILE
  trap 'rm -f -- "$TG_BENCH_BOARD_ID_FILE"' EXIT
  cargo xtask benchmark --os linux --test block-rw \
    --board-config board-jl-lsgd2k10.toml --board-type JL-LSGD2K10
  cargo xtask benchmark --os starry --test block-rw \
    --board-config board-jl-lsgd2k10.toml --board-type JL-LSGD2K10
)
```

两条写盘命令在同一块板上运行。第一条在默认 Linux 自动登录的普通用户 shell 中核对 `uname` 与 `/proc/version` 并执行负载，第二条启动 StarryOS；不会自动提权，需预先具备设备访问和工作目录写权限，`HOME` 与 `/` 必须在同一根设备，且只使用本次重新上传的 helper。启动用例必须输出 `STARRY_JL_LSGD2K10_BOOT_OK`，Starry 写测必须输出 `JL_LSGD2K10_BLOCK_RW_BENCH_PASSED`。LS2K1000 AHCI 没有 polling fallback，因此后一个标志同时覆盖真实 LIOINTC 中断链。写测结束后再次正常启动 Linux并检查 ext4；若发现损坏，应保存串口日志、释放板卡租约并停止验证，不得把 OrangePi-5-Plus 专用的 U-Boot `fsckfix` 流程套到 JL-LSGD2K10。

若静态 musl 程序在 `__malloc_allzerop` 内访问低地址失败，不应在 axstd 或应用中
补同名接口。该符号是 musl mallocng 的内部实现；应先用同一 ELF 对照 QEMU、板端
Linux 与板端 Starry，并检查 LoongArch TLB refill 是否把空目录项正确转换为
全零无效 EntryLo。仓库的 `qemu/system/test-calloc-mallocng` 同时检查匿名页首次
写入和静态 musl `calloc`。

普通 QEMU 没有 LS2K1000/2K1000 machine，不能覆盖 LIOINTC、AHCI 和 GMAC 实板路径；`qemu-loongarch64` 只验证 LoongArch64 通用 EIOINTC/PCH-PIC 路径，不能替代上述板卡验证。

### 3.2 LicheeRV-Nano-SG2002

LicheeRV-Nano-SG2002 使用 U-Boot 串口启动路径，要求开发板已经烧录并能正常进入 Linux。Starry 直接使用板上的 Linux 原生 ext4 根文件系统，默认根分区为 `root=/dev/mmcblk0p2`，不需要再单独制作 Starry rootfs 分区。

#### 3.2.1 实现组件

SG2002 路径需要 someboot 完成固件交接，并由板级支持、串口和 SD 卡驱动建立可交互的 Starry 环境。下表列出各启动阶段的实现入口，排查根设备或控制台问题时应从相应组件开始。

| 类型 | crates | feature 或实现位置 | 作用 |
| --- | --- | --- | --- |
| 早期启动 | `someboot` | `boot/someboot/src/arch/riscv64/` | 接收 U-Boot 传入的 FDT，建立页表并进入内核 |
| CPU 与动态平台 | `ax-cpu`、`axplat-dyn`、`ax-plat` | `axplat-dyn` feature `thead-mae` | 提供玄铁 C906/RISC-V 上下文、陷阱和动态平台接口 |
| 板级支持 | `starry`、`sg200x-bsp` | `starry` feature `sg2002` | 提供 SG2002 板级设备和用户态支持 |
| 驱动发现 | `rdrive`、`ax-driver` | `drivers/ax-driver/` | 根据 FDT 探测并注册板载设备 |
| 串口 | `ax-driver`、`some-serial`、`rdif-serial` | `ax-driver` feature `serial` | 注册运行期硬件控制台和 TTY |
| SG2002 SD | `ax-driver`、`cv181x-sdhci`、`sdhci-host`、`sdmmc-protocol`、`rdif-block` | `ax-driver` feature `cv181x-sdhci` | 使用 CV181x SDHCI、ADMA2 和 IRQ 驱动的 block runtime |
| 根文件系统 | `ax-fs-ng`、`rsext4` | — | 挂载 `/dev/mmcblk0p2` 上的 ext4 rootfs |

板卡构建选择 `--preset licheerv-nano-sg2002`，静态配方位于 `tools/axbuild/src/starry/config/presets/licheerv_nano_sg2002.rs`。其中 `cv181x-sdhci` feature 会启用 CV181x SDHCI、SD/MMC 协议和块设备接口，`sg2002` feature 提供 Starry 所需的 SG2002 板级支持；ITS 由配方显式关联，不猜测或复制同名文件。

#### 3.2.2 构建准备

实板启动前需要准备：

- 能正常进入 U-Boot 的 LicheeRV-Nano-SG2002；
- 已烧录并能启动 Linux 的 SD 卡；
- SD 卡第二分区中可由 Starry 挂载的 ext4 根文件系统；
- 用于 U-Boot 和 Starry 交互的串口连接。

选择 SG2002 构建配置并单独构建内核：

```bash
cargo starry defconfig licheerv-nano-sg2002
cargo starry build
```

也可以不修改默认配置，直接选择内置构建预设：

```bash
cargo starry build \
  --preset licheerv-nano-sg2002
```

该配置使用 `riscv64gc-unknown-none-elf` 目标，并启用 SG2002 板级支持、T-Head MAE、SD 卡和串口驱动。后面的 `cargo starry uboot` 或 `cargo starry board` 都会自动构建，因此只想快速启动时可以跳过这里的 `cargo starry build`。

#### 3.2.3 固件启动方式

SG2002 支持本地串口、远程板卡服务和板级测试三种入口。三者任选其一，不是先后依赖；本地串口启动不是远程启动的前置步骤。下面分别说明各入口的准备方式和成功判据。

#### 3.2.4 本地串口启动

本地启动直接用 UART0 把开发板接到运行 `xtask` 的主机，不需要板卡服务器。`/dev/ttyUSB0` 和 `115200` 是示例配置，实际串口设备名要按主机确认；Windows 原生环境使用对应的 `COMx`。

如果 Windows 能在 PuTTY 中看到 U-Boot，但 WSL 中找不到 `/dev/ttyUSB0`，需要用 USBIPD 把 USB 串口交给 WSL。先在管理员 PowerShell 中查看设备并绑定，`BUSID` 要换成 `usbipd list` 显示的实际值：

```powershell
usbipd list
usbipd bind --busid <BUSID>
```

`usbipd bind` 需要管理员权限。绑定后在普通 PowerShell 中附加到 WSL：

```powershell
usbipd attach --wsl --busid <BUSID>
```

在 WSL 中确认设备，并把当前用户加入串口访问组：

```bash
ls -l /dev/ttyUSB*
sudo usermod -aG dialout "$USER"
```

加入 `dialout` 组后要重新进入 WSL 会话才会生效。先用 `picocom` 查看一次原系统日志，确认串口和波特率正确：

```bash
picocom -b 115200 /dev/ttyUSB0
```

看到 U-Boot 输出后，按 `Ctrl+A`，松开后按 `Ctrl+X` 退出 `picocom`。运行 `cargo starry uboot` 前必须关闭它，否则两个程序会争用同一个串口。然后运行下面的命令，并按工具提示给板卡复位或重新上电，等待它进入 U-Boot 交互阶段。

本地串口启动使用 `uboot` 子命令。默认配置来自 `platforms/axplat-dyn/boards/licheerv-nano-sg2002/boot/licheerv-nano-sg2002-uboot.toml`，串口是 `/dev/ttyUSB0`，波特率为 `115200`：

```bash
cargo starry uboot \
  --uboot-config platforms/axplat-dyn/boards/licheerv-nano-sg2002/boot/licheerv-nano-sg2002-uboot.toml
```

这条路径会构建 `riscv64gc-unknown-none-elf` 目标，并根据 SG2002 的 ITS 模板生成 FIT image，随后通过 U-Boot 的 `loady` 串口传输到 `fit_load_addr = 0x82200000`，再执行 `bootm 0x82200000`。内核入口地址为 `kernel_load_addr = 0x80200000`。

本地默认通过 U-Boot 的 `loady` 从串口传输 FIT 镜像，串口速度较慢。当前仓库使用的 `ostool` 支持在 U-Boot 配置中增加 `[net]` 来尝试 TFTP：可以先复制默认 U-Boot 配置到 `tmp/sg2002-uboot-tftp.toml`，再加入下面的配置。能否成功取决于板卡到宿主机的网络是否可达。

```toml
[net]
interface = "<运行 cargo 的宿主机上连接板卡的网卡名>"
```

`interface` 是宿主机网卡名，不是板卡网卡名。板卡网络可以通过 DHCP 获取地址，或者按实际网络补充 `board_ip`、`gatewayip`、`netmask`。随后用这份副本运行 `cargo starry uboot --uboot-config tmp/sg2002-uboot-tftp.toml`。

如果 TFTP 超时，先检查：宿主机 `interface` 是否填对、板卡能否访问该宿主机地址、路由和网关是否正确、TFTP 服务是否监听在板卡可访问的网卡上，以及防火墙是否允许相应 UDP 流量。若日志显示没有成功使用 TFTP 或仍在使用 `loady`，说明实际还是串口传输。

TFTP 下载完成只说明镜像已传到 U-Boot，不代表已经进入 Starry shell。`STARRY_SG2002_BOOT_OK` 是工具等到 `root@starry:` 提示符后执行 `echo` 得到的输出；如果已经看到内核日志或 BusyBox，却一直没有出现提示符，应继续排查用户态初始化问题。

#### 3.2.5 远程板卡启动

远程启动由 ostool-server 自动完成板卡申请、U-Boot 启动和串口连接，不需要先完成本地 U-Boot 启动。

先向板卡管理员确认服务器地址、端口，以及你的账号是否具有访问和申请板卡的权限。下面使用占位值，不要照抄成真实服务器地址：

```bash
export OSTOOL_SERVER="http://<服务器地址>:<服务器端口>"
export OSTOOL_PORT="<服务器端口>"
```

先查询服务端登记的板卡类型：

```bash
cargo xtask board ls \
  --server "$OSTOOL_SERVER" \
  --port "$OSTOOL_PORT"
```

确认输出中有 `LicheeRV-Nano-SG2002` 后，再执行远程启动：

```bash
cargo starry board \
  --board-config platforms/axplat-dyn/boards/licheerv-nano-sg2002/starry/licheerv-nano-sg2002-board.toml \
  --server "$OSTOOL_SERVER" \
  --port "$OSTOOL_PORT"
```

`--server` 填服务基址，`--port` 填服务端口。管理员网页上的 `/admin/boards` 是网页管理页面路径，不是传给 `--server` 的地址。

`licheerv-nano-sg2002-board.toml` 中维护的是 Starry 侧的运行和判定配置：板卡类型为 `LicheeRV-Nano-SG2002`，shell 提示符为 `root@starry:`，超时时间为 600 秒。进入 shell 后会执行：

```bash
echo STARRY_SG2002_BOOT_OK
```

看到下面的输出表示内核启动、SD 卡 rootfs 挂载和用户态 shell 均已成功：

```text
STARRY_SG2002_BOOT_OK
```

#### 3.2.6 板级启动测试

如果要使用 tests/system 运行板级启动验证：

```bash
cargo starry test board \
  --board licheerv-nano-sg2002 \
  --server "${OSTOOL_SERVER:?set OSTOOL_SERVER}" \
  --port "${OSTOOL_PORT:?set OSTOOL_PORT}"
```

这个入口读取 `tests/system/starry/board/licheerv-nano-sg2002` 下的测试配置；当前目标板启动用例的通过标志是独立一行的 `STARRY_SG2002_BOOT_OK`，同时应看到 Starry 的 `root@starry:` 提示符。

常规远端启动使用 `platforms/axplat-dyn/boards/licheerv-nano-sg2002/starry` 下的配置；板测使用 `tests/system/starry/board/licheerv-nano-sg2002` 下的配置。若启动停在根设备探测阶段，请确认 SD 卡第二分区存在可挂载的 ext4 根文件系统。

### 3.3 尚未公开的板级块设备路径

JH7110 DWMMC、Phytium MCI 和 RK3568 DWMMC 的 portable driver core 仍保留
owned-DMA、IRQ-only 实现与 crate 级测试，但不提供 `ax-driver` 注册 feature
或 Starry 板级构建配置。最近的实机验证分别受只读/损坏介质或无卡状态阻塞，
尚未满足完整写入、fsync、校验和与 teardown 矩阵；在这些证据补齐前，不应将
对应路径当作受支持的根文件系统配置。

## 4. 测试入口

Starry 除了单次启动外，更常见的验证方式是直接进入测试套件。这里的命令会读取 `tests/system/starry` 下的用例配置并运行；迁出的压力测试通过 Starry app 命令显式选择。

```bash
# 全部 tests/system QEMU 测试
cargo starry test qemu --target riscv64gc-unknown-none-elf

# 压力测试
cargo starry app qemu -t stress/git --arch riscv64

# 仅运行指定用例
cargo starry test qemu --target aarch64-unknown-none-softfloat -c qemu/system

# 其他架构
cargo starry test qemu --target x86_64-unknown-none
cargo starry test qemu --target loongarch64-unknown-none-softfloat
```

如果需要板测：

```bash
cargo starry test board --board orangepi-5-plus --test-case native-hardware-smoke --server "${OSTOOL_SERVER:?set OSTOOL_SERVER}" --port "${OSTOOL_PORT:?set OSTOOL_PORT}"
cargo starry test board --board licheerv-nano-sg2002 --server "${OSTOOL_SERVER:?set OSTOOL_SERVER}" --port "${OSTOOL_PORT:?set OSTOOL_PORT}"
cargo starry test board --board visionfive2 --server "${OSTOOL_SERVER:?set OSTOOL_SERVER}" --port "${OSTOOL_PORT:?set OSTOOL_PORT}"
```

详细说明见：[Starry 测试套件设计](/docs/build/starry/test)

## 5. 常见问题

### 5.1 `Compiling` 阶段提示无法删除旧文件

通常是因为之前用 `root` 或 `sudo` 运行过构建，`target/` 里留下了属于 `root` 的文件。先检查：

```bash
find target -user root -print
```

再把这些文件的所有者改回当前用户：

```bash
sudo chown -R "$(id -u):$(id -g)" target
```

### 5.2 已经出现 `Running ... defconfig` 才报错

`defconfig` 阶段会写默认配置和命令快照。此时检查 `tmp/` 和 `tmp/axbuild/` 中是否有属于 `root` 的条目：

```bash
find tmp -user root -print
sudo chown -R "$(id -u):$(id -g)" tmp
```

修正后重新执行原命令。不要用 `sudo` 运行 `cargo starry`，以免再次产生归属为 `root` 的构建产物。

### 5.3 SG2002 启动停在用户态初始化

如果串口里已经出现内核日志和 BusyBox，随后反复出现 `ls: /sys/class/udc/: No such file or directory`，并伴随 `misc_deregister`、`vb_done_handler` 等符号未解析的报错，一直没有出现 `root@starry:` 提示符，这组日志说明启动已经进入用户态，不应先按镜像传输失败处理。从现有复现看，更可能是 SD 卡中原有 Linux 的用户态初始化脚本或厂商内核模块不能与 Starry 配合工作；具体是哪一个脚本或模块导致，还需要进一步定位。

可以先做一次只验证内核、SD 卡 rootfs 和串口的最小 shell 启动。保留默认配置不动，复制一份本地临时配置：

```bash
cp platforms/axplat-dyn/boards/licheerv-nano-sg2002/boot/licheerv-nano-sg2002-uboot.toml \
  tmp/sg2002-serial-shell-check.toml
```

在 `tmp/sg2002-serial-shell-check.toml` 顶层加入下面这一行 `cmdline`。它来自现有的 SG2002 板级测试配置，只为启动一个最小交互 shell：

```toml
cmdline = 'root=/dev/mmcblk0p2 rootwait rw console=ttyS0,115200 earlycon=sbi riscv.fwsz=0x80000 release loglevel=0 init=/bin/sh HOME=/root USER=root HOSTNAME=starry -- -c "cd /root; export PS1=$USER@$HOSTNAME:~#; exec /bin/sh -i"'
```

然后运行：

```bash
cargo starry defconfig licheerv-nano-sg2002
cargo starry uboot \
  --uboot-config tmp/sg2002-serial-shell-check.toml
```

成功时应出现 `root@starry:~#` 提示符，并看到工具执行的 `echo STARRY_SG2002_BOOT_OK` 输出。

这个办法只用于判断内核、SD 卡 rootfs、串口和最小 shell 是否正常。`init=/bin/sh` 会绕过 SD 卡上的原厂初始化脚本和厂商服务，不是日常正常启动的替代方案；不要直接改写默认的 `platforms/axplat-dyn/boards/licheerv-nano-sg2002/boot/licheerv-nano-sg2002-uboot.toml`，也不要提交 `tmp/` 下的临时文件。如果要在原厂 init 下正常进入完整系统，仍需单独处理厂商脚本和内核模块的兼容问题。
