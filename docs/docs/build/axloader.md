---
sidebar_position: 13
sidebar_label: "Axloader"
---

# Axloader

`cargo xtask axloader` 为 x86_64、LoongArch64 和 RISC-V64 构建原生 UEFI 装载器。三种架构共享 SNP/smoltcp 网络、串口身份、HTTP v7、ELF 校验和 someboot 固件交接；EFI 入口与 launcher 产物按目标选择。

客户端只上传实际文件；设备按本地 `TargetSpec` 检查 machine、EFI 符号和装载约束，并从本机符号约定选择入口。通用 legacy LoongArch axstd 后端仍保留，但不是新默认路径；LoongArch 原生路径直接加载目标 ArceOS ELF。

## 1. 构建入口

本地入口由 `tools/axbuild/src/axloader/mod.rs` 提供。网络启动目标为 `x86_64-unknown-uefi`、`loongarch64-unknown-uefi` 和 `riscv64-unknown-uefi`，产物包含负责选择 A/B 槽的启动器和提供设备接口的装载器。LoongArch 和 RISC-V 使用自定义 ELF/PIC target，再由 `llvm-objcopy` 生成零 ImageBase、无 PE base relocation 的 EFI。

### 1.1 命令

`build` 构建 EFI 文件，`test qemu` 依次执行宿主测试、UEFI target 检查、release 构建和目标对应的启动场景。

```text
cargo xtask axloader <subcommand>
  build   构建 axloader EFI，或通过 --preset 构建 AArch64 直接启动产物
  test
    qemu  执行宿主测试及目标对应的 QEMU 启动测试
    board 通过 ostool-server 在远端板卡运行 AArch64 直接启动验证
```

从工作区根目录执行对应架构的命令。三个目标均验证网络启动与 OTA，RISC-V 还验证本地 ESP。

```bash
cargo xtask axloader build --target riscv64-unknown-uefi --release
cargo xtask axloader test qemu --target riscv64-unknown-uefi
cargo xtask axloader build --target x86_64-unknown-uefi --release
cargo xtask axloader build --target loongarch64-unknown-uefi --release
cargo xtask axloader test qemu --target x86_64-unknown-uefi
cargo xtask axloader test qemu --target loongarch64-unknown-uefi
cargo xtask axloader test qemu --target loongarch64-unknown-uefi \
  --firmware-code /path/to/code.fd --firmware-vars /path/to/vars.fd
```

### 1.2 产物与布局

三种原生 UEFI 目标共用 ELF 装载与 `BootExecution`。通过 A/B 启动器进入已校验的槽位时，装载器使用 HTTP，忽略 ESP 上遗留的 `kernel.elf`。槽位状态、试启动标记或镜像摘要校验失败时，装载器将错误返回给启动器或固件，避免误启动旧内核。

直接执行主映像时，优先读取 `EFI/BOOT/kernel.elf`。没有文件系统或找不到该文件时启动 HTTP 服务，读取出错或内核无效时返回固件。直接执行主映像不启用槽位 OTA。网络启动仅用于可信隔离网络。

RISC-V 本地启动时使用 `target/riscv64-unknown-uefi/release/axloader.efi`。
将它作为 `EFI/BOOT/BOOTRISCV64.EFI`，在同一 ESP 的 `EFI/BOOT/` 放置
保留符号表的 `kernel.elf`，按需添加 `cmdline.txt` 和 `initramfs.cpio`。
固件启动装载器后，装载器解析 ELF 的 `efi_pe_entry`，由目标内核退出 Boot Services。
RISC-V 和 LoongArch64 原生加载器都要求保留 `__rela_dyn_begin` 和
`__rela_dyn_end`。内核入口只处理这两个符号之间的 RELA 记录。
装载器按 `PT_LOAD` 核对装入内存的重定位节，拒绝范围外的记录及非空的 REL、RELR 节。

RISC-V 测试默认通过 ostool 获取 EDK II，缓存目录可用 `TGOS_OVMF_DIR` 指定。
也可用 `--firmware-code` 和 `--firmware-vars` 指定一对本地固件文件。
两份模板都可以是只读文件。请使用固件随附的原始 VARS 模板，旧虚拟机保留的
启动项可能与网络测试的磁盘路径不匹配，导致 EDK II 直接进入 Shell。
本地 ESP 每次启动使用独立的变量文件副本，默认超时为 90 秒，可用 `AXBUILD_TEST_TIMEOUT_SCALE` 放大。
RISC-V 测试内核和配置位于 `boot/axloader/test-payloads/riscv64-efi/`。
`build-flat.toml` 构建平坦地址的 Hello World，
`build-runtime.toml` 构建高地址的运行时服务测试内核。
拒绝用例复用第二次构建的 ELF，只修改内存副本中的一条重定位记录。
测试日志保存在目标目录下的 `axbuild/arceos-riscv64-uefi/run-*/serial.log`。

`run_loader_build()` 为三种原生架构生成两个 EFI 文件，安装后的 ESP 由固定启动器选择装载器槽，普通 OTA 只写非活动槽。

| 产物 | ESP 位置 | 职责 |
| --- | --- | --- |
| `axloader-launcher.efi` | `EFI/BOOT/BOOTX64.EFI`、`BOOTLOONGARCH64.EFI` 或 `BOOTRISCV64.EFI` | 校验双状态记录和槽摘要，选择 A/B 槽，处理未确认试运行的回滚 |
| `axloader.efi` | `EFI/AXLOADER/A.EFI` 或 `B.EFI` | 主映像，广播设备并提供启动与 OTA 接口 |

`axloader::ota::State` 保存稳定槽、待试槽、摘要、升级 ID、来源和结果；`axloader::ota::OtaDisk` 负责 `STATE0.BIN`、`STATE1.BIN` 与槽文件的 Flush 和读回校验。两份状态都损坏或没有可信槽时，启动器停止并要求外部介质恢复。

### 1.3 LoongArch 原生 EFI

LoongArch 新默认入口为 `loongarch64-unknown-uefi`。裸入口在 Rust 全局和分配器初始化前保存固件参数、对齐栈、清 BSS，并应用 `R_LARCH_RELATIVE` 重定位。最终 PE 使用 machine `0x6264`、EFI application subsystem、零 ImageBase 和无 PE base relocation；ELF 构建阶段拒绝 `SHT_REL`、非空 RELR 和其他 relocation 类型。

构建器和安装文件分别为：

```text
target/loongarch64-unknown-uefi/release/axloader.efi
target/loongarch64-unknown-uefi/release/axloader-launcher.efi
```

装载器保持 Boot Services 存活，通过 `someboot::handoff::PreparedHandoff` 安装 LoadOptions 和 Linux EFI initramfs provider。目标以 `efi_pe_entry` 完成自身重定位并建立执行环境，随后自行调用 `ExitBootServices`。

启动器和装载器都在 UEFI helpers 初始化成功后、任何 OTA/网络/SerialIO 等待之前，通过标准 Boot Services 关闭固件 watchdog。BDS 通常在 `StartImage` 前启用五分钟计时器；长期驻留的无人值守 loader 必须显式取消，timeout 设为 0 且 `WatchdogCode` 使用应用区合法值 `>= 0x10000`。`SetWatchdogTimer` 失败必须输出诊断并按初始化失败返回，不能静默继续。该操作不调用 `ExitBootServices`，目标仍负责退出 Boot Services。龙芯固件报告的 `V00011003`/`WatchdogTimerDxe` 是 watchdog 到期事件，不是 LoongArch CPU fault。

### 1.4 Legacy LoongArch EFI

LoongArch 目标使用 `loongarch64-unknown-none-softfloat` 和 `arceos-efi`，由
`boot/axloader/build-loongarch64-unknown-none-softfloat.toml` 选择
axstd、FAT/NVMe 和 `efi-handoff` 能力，再由
`boot/axloader/qemu-loongarch64.toml` 配置 `virt`、virtio-net、NVMe/FAT
磁盘、`uefi = true` 和 `to_bin = true`。`axstd_loader::run()` 负责单任务轮询
发现和 HTTP 路由。`TargetSpec::LOONGARCH64_EFI` 固定 ELF machine 为
`EM_LOONGARCH`，入口为 `efi_pe_entry`。someboot 准备类型化资源并定义共享的
`HandoffSpec`，somehal 接管资源池，`axstd_loader::handoff::PreparedHandoff`
持有归档分配和待发布记录。ArceOS 停稳后，someboot 发布记录，在目标返回时撤销。

`boot-resources` 可以独立使用；`efi-handoff = ["efi", "boot-resources"]` 开启生产端，
普通 EFI 消费始终跟随构建脚本的 `cfg(efi)`。原生 UEFI target 只编译 someboot
公共能力与固件适配，不带入内核入口、分页或 SMP。LoongArch 的 v4 配置表承载资源
快照、镜像、cmdline/initramfs 和应用元数据，不包含固定三池或 OTA 槽位字段；
GUID 为 `7b9fa931-a25b-d043-b13c-63435428c473`。v2/v3 已拒绝，迁移须同时重建
生产者、目标与 A/B 槽。完整边界见[设计文档](https://github.com/rcore-os/tgoskits/blob/dev/docs/design/someboot-boot-resources.md)。

axloader 是可选加载应用。直接启动时，固件从 ESP 启动内核自己的 EFI 文件。原生 axloader 的标准交接由目标内核退出 Boot Services。LoongArch legacy 交接由已经启动的内核发布 post-EBS 快照，目标接收后沿用已退出服务的上下文。原生目标返回后，`PreparedHandoff::finish()` 完成撤销再释放镜像和租约。收到 `RollbackFailed` 时加载器复位。

`axstd_loader::run()` 在启动及每次连接处理后发送 UDP 公告，阻塞等待连接期间
不周期重发。依赖公告发现的服务端须先就绪；服务端后启动或启动广播丢失时，
使用已知设备 IP 直接访问 HTTP 接口。

两前端使用 `http_control::Route` 共享 v7、epoch/trial 准入，三种 GET 状态查询
无需 epoch，单值控制头重复时返回 `400`。v7 是唯一运行协议；非 v7 修改请求在
解析 body、接管串口或写入文件前返回顶层 `unsupported_protocol`，不进入旧协议
解析器。`elf::ElfImage::parse(image, target)` 只接收本机 `TargetSpec`，统一解析
并校验可执行 EFI 入口；具体装载地址、内存申请和缓存维护由后端负责。LoongArch 在最终跳转前
通过 `ax-runtime::handoff::enter()` 同步文件系统、停止块设备与网络 DMA、join
网络任务、关闭串口及本核中断；当前限定一个运行处理器。停稳失败或保持调用方
执行上下文的 EFI 目标返回时复位；已接管栈、MMU 或处理器状态的内核不得返回。

```bash
cargo xtask arceos build \
  --package axloader \
  --config boot/axloader/build-loongarch64-unknown-none-softfloat.toml
cargo xtask arceos qemu \
  --package axloader \
  --config boot/axloader/build-loongarch64-unknown-none-softfloat.toml \
  --qemu-config boot/axloader/qemu-loongarch64.toml
```

要验证目标 ELF 的正向交接，先构建独立的 ArceOS EFI 应用并打包宿主归档：

```bash
cargo xtask image pack-initramfs tests/fixtures/host-initramfs \
  target/axbuild/host-initramfs/loong-host.cpio
cargo xtask arceos build \
  --package arceos-helloworld \
  --config boot/axloader/build-loongarch64-helloworld-efi.toml
```

该配置启用 `loong-efi-smoke`，使用 `loongarch64-unknown-none-softfloat`、
`ax-std/efi`、cmdline/initramfs smoke 特性，生成
`target/loongarch64-unknown-linux-musl/release/arceos-helloworld`。目标应用的
输出用于确认 EFI 入口已经完成 cmdline 和宿主 initramfs 交接。

完整 LoongArch 回归由以下入口统一构建并运行，不需要手动保留后台 QEMU：

```bash
python3 boot/axloader/scripts/loong-qemu-smoke.py
```

脚本先执行 `boot-resources` 独立资源应用，再根据 `qemu-loongarch64-http.toml`
创建独占 FAT、QMP socket 和空闲宿主端口，运行正常 HTTP/OTA/ELF 与 FAT 写满两组
场景。loader 构建配置中的 `to_bin = true` 让 `arceos build` 在准备 FAT 前生成
EFI `.bin`。失败时输出 QEMU 日志并停止自己创建的进程组。可加
`--output-dir /tmp/loong-efi` 保留本次运行证据。需要 QEMU LoongArch、dosfstools、
mtools 和 `python3`。

LoongArch 的持久文件位于 FAT 卷的 `axloader/` 目录：`A.EFI`、`B.EFI`、
`STATE0.BIN` 和 `STATE1.BIN`。`LaOta::prepare_bootstrap()` 在进入待试槽前提交
`attempted`；`ota::handoff` 编解码应用自己的槽位和代次，someboot 仅传递有界
元数据。确认由 `LaOta::confirm()` 按升级 ID 和来源提交。没有可信启动熵时先提交
持久代次，再派生 `boot_epoch`；继承入口复用父 loader 已提交的代次。

axloader 的静态计划声明 32 MiB 镜像区（`0x200000`）、256 MiB 归档区、32 MiB
EFI 槽执行区和 32 MiB 原文件区。首次启动在退出服务前通过
`InitialContents::FirmwareBootImage` 保存最初固件启动文件，再校验、Flush 并读回
`A.EFI`，最后创建状态记录；不使用已修改的运行镜像字节。该配置要求最初从可读的
EFI 文件系统启动，源文件不超过 32 MiB，来源不可用或必需资源申请失败时停止。
仅接受 `ImageBase = 0`、无 base relocation directory 的 someboot LoongArch PE。
继承阶段保留同一份固件来源文件，当前槽身份以持久状态为准，缺失状态时拒绝建档。
非 EFI LoongArch、UHI FDT handoff 和 AArch64 EFI 镜像生成不在本阶段。

### 1.5 AArch64 直接启动

AArch64 `arceos-direct` 采用两段内存启动，用于 `qemu-aarch64`（EL1）与 Rockchip 目标板（`orangepi-5-plus`、`roc-rk3568-pc`，两者均启用 `direct-el2` 运行并交接非 VHE EL2）。第一阶段保持板载 U-Boot 不变，仅由原 U-Boot 选择 `axloader` FIT 与初始板级 DTB 装入 RAM 并设置临时变量；无刷写或持久化操作，无 U-Boot 菜单，不修改 OS 代码，不新增 CI 工作流，也不执行 fsck。第二阶段由 `axloader` 在单核运行，通过 `ax_runtime::RootPolicy::Deferred` 延迟默认根挂载，由 `storage::inspect()` 调用 `open_readonly_volume()`（`VolumeAccess::ReadOnly`）严格只读探测一个普通文件（脏 ext4 卷直接中止，不回放日志、不写盘）后关闭句柄，再取得目标载荷并执行交接。该路径不提供 OTA 或 A/B 槽（`ota = None`），不落盘缓存载荷。

`boot/axloader/src/arm64.rs`、`arm64/dtb.rs`、`arm64/dtb/parse.rs` 与 `arm64_image.rs` 负责解析并校验未压缩可重定位 AArch64 `Image`，按 2 MiB 对齐基址加 `text_offset` 申请连续物理页，合并或克隆私有 DTB，同时构造过渡页表与 EL1/EL2 跳板。下表列出各预设对应的构建配置、异常级、运行配置和真实磁盘选择器；所有 `root=` 与 `axloader.file=` 均以对应 TOML 文件为准。

| 预设 | 构建与运行配置 | 异常级 | 磁盘选择器与探测文件 | 临时 U-Boot 命令 |
| --- | --- | --- | --- | --- |
| `orangepi-5-plus` | `build-aarch64-orangepi-5-plus.toml` / `board-orangepi-5-plus.toml` | `direct-el2`（非 VHE EL2） | `root=PARTLABEL=bootfs ro rootfstype=vfat`，`axloader.file=/orangepiEnv.txt` | `pci enum`、`bootdev hunt ethernet` |
| `roc-rk3568-pc` | `build-aarch64-roc-rk3568-pc.toml` / `board-roc-rk3568-pc.toml` | `direct-el2`（非 VHE EL2） | `root=PARTLABEL=boot ro rootfstype=ext4`，`axloader.file=/rk3568-firefly-roc-pc-se.dtb` | `fdt addr ${fdtcontroladdr}`、`fdt set /chosen bootargs ro` |
| `qemu-aarch64` | `build-aarch64-qemu.toml` / `qemu-aarch64-http.toml` | EL1 | `root=/dev/vda ro rootfstype=ext4`，`axloader.file=/etc/hostname` | 无（QEMU 直接引导） |

两块 Rockchip 预设的运行配置还仅在装载器阶段传入 `irqchip.gicv3_nolpi=1`，确保 GICv3 LPI 保持未初始化，避免其内存表在交接后成为悬空引用；默认载荷的 `payload_cmdline()` 不会透传该参数。交接前会回读 GICv3 系统寄存器接口和各个 redistributor 的 LPI 使能位。若有活动 LPI，设备拒绝启动，防止新内核复用中断控制器仍在引用的内存。上述预设文件位于 `boot/axloader/`，构建与测试由 `tools/axbuild/src/axloader/` 统一提供。

```bash
# 构建 AArch64 直接启动预设
cargo xtask axloader build --preset qemu-aarch64
cargo xtask axloader build --preset orangepi-5-plus
cargo xtask axloader build --preset roc-rk3568-pc

# 运行 QEMU 回归（含宿主测试、只读 ext4 探测、UDP 发现、负向检查与二次内核启动）
cargo xtask axloader test qemu --target aarch64-unknown-none-softfloat

# 常规板池验证使用默认的 session 模式
cargo xtask axloader test board --board orangepi-5-plus --transport session
cargo xtask axloader test board --board roc-rk3568-pc --transport session

# 传入自定义未压缩可重定位 AArch64 Image 与可选伴随文件
cargo xtask axloader test board --board orangepi-5-plus \
  --kernel /path/to/Image \
  --target-dtb /path/to/board.dtb \
  --overlay /path/to/fix.dtbo \
  --initramfs /path/to/initramfs.cpio \
  --cmdline "console=ttyS2,1500000 rdinit=/init axrun=test1" \
  --success-regex "AXLOADER_INIT_OK pid=1 .*axrun=test1"
```

板池通过 UDP 2998 广播发现运行 v7 服务的装载器。若能访问板端 `GET /api/v1/status`，但板池仍显示 `waiting_device`，请检查板端串口是否出现 `loader_discovery_error`，并确认板池网口能收到该板 MAC 发出的广播。`announce_status()` 为发现套接字单独启用 `SO_BROADCAST`，发送失败后会在下一周期重试。QEMU 用例通过 `wait_for_discovery()` 最多等待 6 秒，由 `has_discovery()` 检查以太网广播、默认用户网络的 IPv4 目的地址 `10.0.2.255` 和 UDP 目的端口 `2998`，再核对广播源 IP 与本轮 `network_ready` 报告的地址，以及广播与 HTTP 返回的设备身份。

ROC-RK3568-PC 的独立 Axloader 测例通过 HTTP Boot 加载本次构建的 ARM64 `Image`。
板载 Axloader 需要在 DWMAC 关停复位后写回原 MAC。若设备树未提供有效地址，下一阶段的驱动会从站地址寄存器读取。两处均无有效地址时，请先更新板载 Axloader。
测例要求从 `PARTLABEL=boot` 严格只读打开 `/rk3568-firefly-roc-pc-se.dtb`，串口须出现含非零长度、SHA-256 和卷标识的 `axloader_file_ok`。
板测可通过 `axloader.file=/boot/rk-kernel.dtb` 指定不含空格的文件路径，未指定时使用默认路径。长度、摘要和 `volume=disk` 开头的磁盘标识必须出现在同一行。
遇到 `mount:unclean_state` 时，先在原挂载系统中正常卸载该分区，再运行测例。即使后续网络交接完成，文件探测失败仍会导致整项测试失败。

要验证 GMAC 交接，先准备启用了 `ax-driver/rk3568-gmac` 和 Info 日志的 Starry ARM64 Image。可复用 RK3568 的 `block-rw-bench` 产生的 `starry.bin`。在仓库根目录执行以下命令，按需追加 `--server`、`--board-id` 或 `--board-config`。

```bash
cargo xtask axloader test board --board roc-rk3568-pc --transport session \
  --kernel target/aarch64-unknown-none-softfloat/release/starry.bin \
  --cmdline "root=PARTLABEL=rootfs ro axfs.root_only rootfstype=ext4 console=ttyFIQ0 earlycon=uart8250,mmio32,0xfe660000 irqchip.gicv3_nolpi=1 init=/bin/sh" \
  --success-regex 'eth[0-9]+: DHCP acquired address '
```

命令自动检查 Starry 是否取得 DHCP 租约。验证 MAC 交接还需手动核对串口日志。以 `axloader_fetch_ok` 之后的 `runtime_handoff_devices_stopped` 为界，确认同一网口前后的 `link up` 地址一致，且 Starry 的 `DWMAC station address from register` 显示该地址。若 Starry 使用了设备树预置地址，就无法据此确认寄存器恢复。

ROC-RK3568-PC 的 AxVisor Linux 测例在 `board-roc-rk3568-pc.toml` 中设置 `http_boot_image = true`。板池使用 HTTP Boot 时，ostool 从本次构建的 AxVisor ELF 生成并上传原始 ARM64 `Image`。这份镜像用于启动 AxVisor，Linux 客户机内核仍由虚拟机配置中的 `kernel_path` 指定。

每个预设的装载器产物分别放在 `$CARGO_TARGET_DIR/axbuild/axloader/presets/<preset>/` 下。默认根目录为工作区的 `target/`。这样三种配置即使同时编译，也不会在准备 FIT 或启动 QEMU 时误用同名产物。

上例假设归档中的 `/init` 打印进程号和 `/proc/cmdline`。使用自己的内核时请换成它实际输出的成功标识。自定义载荷还会继续执行 `--board-config` 中的 `shell_check_steps`。例如可以先匹配 AxVisor 报告启动了一个客机，再等 `axvisor:/$`，发送 `vm console 1`，最后检查客机输出。内置 Hello 测试仍校验本次运行标识。

下表列出 `cargo xtask axloader test board`（`ArgsTestBoard`）的全部参数、默认值与依赖约束。未传入 `--kernel` 时默认构建内置 `arceos-helloworld`。

| 参数 | 默认值 | 约束与说明 |
| --- | --- | --- |
| `--board` | 必填 | `orangepi-5-plus` 或 `roc-rk3568-pc` |
| `--transport` | `session` | `session`（现有 `ostool-server` 租约与 `AXFETCH`）或 `direct`（直连 HTTP v7） |
| `--server` / `--port` | 继承配置 | 覆盖 `ostool-server` 地址或端口 |
| `--board-id` | 无 | 在板池内指定具体板卡 ID（如 `ROC-RK3568-PC-2`） |
| `--wait-secs` | `300` | 等待租约分配的最大秒数 |
| `--board-config` | 预设 TOML | 覆盖板卡运行配置 TOML 路径 |
| `--device-host` | 自动发现 | 覆盖设备 IPv4/主机名，仅允许配合 `--transport direct` |
| `--device-port` | `2999` | 覆盖设备 HTTP v7 端口 |
| `--kernel` | 无 | 未压缩标准 AArch64 `Image`（上限 128 MiB），须同时提供 `--success-regex` |
| `--target-dtb` | 无 | 随 `--kernel` 传入的目标 DTB（上限 2 MiB） |
| `--overlay` | 空 | 可重复的 `.dtbo`，依赖 `--target-dtb`，按顺序经宿主 `fdtoverlay` 合并后再发送 |
| `--initramfs` | 无 | 随 `--kernel` 传入的非空 `initramfs` 镜像 |
| `--cmdline` | 无 | 随 `--kernel` 原样透传的命令行（不注入 `axloader.run_id=` 或 `console=`） |
| `--success-regex` | 无 | 配合 `--kernel` 使用，在 `runtime_handoff_devices_stopped` 之后匹配 |

板池的 `test board` 按板型分配设备。多块同型号板并用时可传 `--board-id ROC-RK3568-PC-2`。服务端根据租约持有串口，宿主客户端无需指定 `/dev/ttyUSB*`。

使用 axbuild 本地 U-Boot 入口时，`AppContext::run_prepared_uboot()` 在运行配置的 `serial` 字段中支持以下写法。波特率仍由 `baud_rate` 指定。接线主机可以用 `ls -l /dev/serial/by-id/ /dev/serial/by-path/` 核对 Linux 设备。

| 本地配置示例 | 选择方式 |
| --- | --- |
| `serial = "auto"` | 只有一个 USB 串口时选中，缺失或多个候选时停止 |
| `serial = "serial_number:FT123456"` | 按 USB 转串口设备的序列号匹配 |
| `serial = "usb_id:/dev/serial/by-id/usb-FTDI_FT232R_USB_UART_FT123456-if00-port0"` | 区分同一设备上的不同接口 |
| `serial = "usb_path:/dev/serial/by-path/pci-0000:00:14.0-usb-0:1:1.0-port0"` | 按 USB 拓扑选择固定插口 |
| `serial = "/dev/ttyUSB0"` | 沿用显式设备路径 |

自动选择不向候选设备发送中断或探测字符。多口转接器可能共用序列号，遇到歧义应指定接口或物理路径。U-Boot 加载 FIT 后，宿主还要从同一控制台核对本轮身份帧。`--transport direct` 只选择网络传输方式，板测仍需确认 `bound`，不会自动放宽为串口协议的 `direct` 授权。

选用 `--transport session` 时，板池可以通过 U-Boot 或板载 Axloader 启动待测镜像。登记为 `httpboot` 的板卡由服务器推送待测镜像，随后由待测 Axloader 从会话文件服务下载目标内核。

板载 Axloader 也可能输出文件探测结果和身份帧。无论通过 U-Boot、HTTP Boot 还是指定预构建的 `Image` 启动，板测都使用本轮标记隔离串口日志。待测 Axloader 在探测文件前输出独立一行 `axloader_probe_start: <seed>`。`session` 与 `direct` 只接受本轮 `axloader.seed` 对应的完整标记行之后的证据。标记缺失时测试不会通过，标记后出现冲突的身份帧仍会导致失败。

**可选的实板直连验证**

仅当运行 `cargo xtask` 的宿主能够直接访问板端 HTTP v7 服务（默认 TCP 2999）时使用以下命令。宿主只能访问板池服务器时，使用上面的 `session` 模式即可。AArch64 QEMU 的直接启动检查使用本机端口转发，不依赖板池内网。

```bash
cargo xtask axloader test board --board roc-rk3568-pc --transport direct
```

**板池会话与直连的协议区别**

`session` 模式复用现有 `ostool-server` 板卡租约。`aarch64_board.rs` 将 `kernel.bin` 及清单声明的同级 `target.dtb`、`initramfs.bin` 暂存为 `ostool` 临时会话文件，把紧凑 `DeviceBootJob` JSON 的 SHA-256 写入待测镜像的临时 `bootargs` 的 `axloader.fetch=<64位小写十六进制>`；板端输出的身份帧与本轮 `axloader.seed` 一致且出现 `axloader_fetch_ready` 后，宿主经受管串口发送 `AXFETCH ${sessionFile:kernel.bin} <manifest-json>`。`boot/axloader/src/boot_fetch.rs` 先校验清单 SHA-256 与 `axloader.fetch=` 一致，再以明文 HTTP/1.1 GET（限定 IPv4:port/path，拒绝重定向、`Transfer-Encoding` 与非 `identity` `Content-Encoding`）下载内核，存在 `dtb` 或 `initramfs` 时将末尾 `/kernel.bin` 替换为 `/target.dtb` 或 `/initramfs.bin`。逐项核对 `Content-Length` 与 SHA-256 后复用同一个 `BootJobStore` 与 `Arm64Backend` 准备交接。`session` 模式不是 v7 入站事务，也不声称完成了 v7 上传。

未设置 `axloader.fetch=` 的设备始终进入 v7 服务端模式；畸形或重复的 `axloader.fetch` 参数直接失败退出。`--transport direct` 走完整 HTTP v7 路径，要求宿主可路由到板卡 IP 并支持可选 `dtb` 与 `initramfs`。默认内置 `arceos-helloworld` 的命令行由 `payload_cmdline()` 按白名单仅保留 `console=`、`earlycon=` 与本轮 `axloader.run_id=`，不透传 `root=`、`axloader.seed=`、`axloader.fetch=` 或 `irqchip.gicv3_nolpi=1`；自定义 `--kernel` 原样透传可选 `--cmdline`。

交接契约遵循 [Linux AArch64 启动规范](https://docs.kernel.org/arch/arm64/booting.html)，仅接受未压缩、小端、4 KiB 或未指定页大小且置位 `FLAG_PHYS_PLACEMENT_ANY` 的可重定位 `Image`（上限 128 MiB，拒绝 ELF 与 gzip），要求 2 MiB 对齐基址加 `text_offset`、1 GiB 对齐 32 GiB 共享 initrd 窗口、8 字节对齐且不大于 2 MiB 的输出 DTB、4 级 4 KiB 分页及 `MAIR` 槽 1 为 `0xff`。`boot/axloader/src/arm64/dtb.rs` 与 `dtb/parse.rs` 校验显式根单元宽度与板卡 `compatible` 首项，合并 `memreserve`、实时 `/memory`、`/reserved-memory`（跳过实时空占位符，对静态全零长度目标占位符保留 phandle 并填入实时 `reg`，拒绝 `no-map` 冲突）与 `/psci`；固件/EL3 须初始化 `CNTFRQ_EL0`、维持 `/psci` 一致性并在 EL1 路径允许按组和路维护缓存。跳板在 `components/arch/ax-cpu/src/arch/aarch64/boot.rs` 中完成 PoC/LoC 缓存维护、定时器屏蔽与（EL2 下）二阶段及陷入清除，以 `x0 = dtb_pa`、`x1..x3 = 0` 跳转物理入口。

QEMU 的 `-kernel` 启动可能未给 PL011 写入波特率分频值。测试配置显式传入 `axloader.baud=115200`。仅当活动 UART 没有已知速率时，`configure_uninitialized_uart()` 才会等待输出排空，调用控制台驱动设置 8N1，并在成功后报告速率。实板继续沿用 U-Boot 留下的有效设置。

QEMU 回归会创建临时只读 ext4 镜像，并通过 `V7Client::verify_negative_flows()` 执行负向探测（旧协议版本、过期 epoch、未知任务 ID、摘要不匹配、未绑定串口启动以及无效 AArch64 `Image` 触发 `422 image_load_failed` 后重放/取消）；同时启用 `qemu-fail-202-write` 注入一次 `202` 响应写失败，确认作业保持 `ready` 并可按同 ID 重试后进入目标内核。

验收需在同一运行日志中按顺序核对完整证据链。仅观察到网卡枚举、获得 IP、返回 HTTP `202` 或打印 `ready_to_handoff` 均不能判定通过。

| 日志标记或现象 | 含义与判定要求 |
| --- | --- |
| `axloader_file_ok: path=... bytes=... sha256=... volume=disk...` | 严格只读挂载未触发写入或日志回放，目标普通文件长度与摘要已核对 |
| `axloader_file_error: ...` | 只读探测失败；诊断允许继续执行网络步骤，但最终仍判定失败 |
| `AXLOADER-SERIAL/1 <32 位小写十六进制 ID>` | `session` 核对临时随机标识，v7 核对 HTTP 的 `serial.serial_id` 与真实控制台输出 |
| `axloader_fetch_ready` 与 `axloader_fetch_ok: bytes=... sha256=...` | `session` 模式收到 `AXFETCH`，完成清单摘要、HTTP GET、长度与 SHA-256 校验（失败打印 `axloader_fetch_error: ...`） |
| `network_ready: arch=aarch64 mac=... ip=... port=2999 epoch=...` | `direct`（v7）模式活动以太网口与本轮 `boot_epoch` 已就绪，须与 HTTP v7 查询结果一致 |
| `ready_to_handoff`、`runtime_handoff_devices_stopped` | 交接准备完成且运行时已完成设备与中断停稳 |
| `HOST_CMDLINE:`（含本轮 `axloader.run_id=`）与 `Hello, world!` | 默认内置载荷已接管并输出自身结果 |
| `--success-regex` 匹配 | 自定义 `--kernel` 在 `runtime_handoff_devices_stopped` 之后匹配指定正则 |
| `ram_probe_failed`、`runtime_handoff_failed`、`arm64_handoff_aborted`、`handoff_aborted` | 探测或交接中止，立即判定失败 |

实际运行与验证结果归入对应拉取请求，本文不对未验证目标作已通过结论。协议细节与架构分层见[设计文档](https://github.com/rcore-os/tgoskits/blob/dev/docs/design/axloader-rockchip.md)及 `boot/axloader/README.md`。

### 1.6 RISC-V 原生 EFI

RISC-V 使用仓库自定义的 `riscv64-unknown-uefi`，`src/arch/riscv64/mod.rs` 内联固件入口汇编，在进入 Rust 前完成自身相对重定位和指令同步。`target::RISCV64_EFI` 接收 `EM_RISCV` ELF64，目标内核入口为 `efi_pe_entry`。

主映像和启动器在重定位后都切换到各自的 128 KiB 私有栈。进入网络循环时，
`Fdt::prepare()` 只使用 EFI 配置表中的设备树。先验证头部和整个设备树的内存覆盖，
再检查结构、计时频率与保留区。树位于启动服务数据页时，将它复制到 ACPI 可回收页，
直到内核接管或应用返回。缺少有效固件树时，axloader 在启动网络前报告
`loader_fdt_unavailable` 并退出。ESP 中遗留的 `EFI/BOOT/board.dtb` 会被忽略。

仓库锁定的 `ostool 0.35.0` 可用
`ostool axloader run --device http://192.0.2.1:2999 --kernel kernel.elf --dtb board.dtb`
直连。省略 `--dtb` 时内核沿用固件树。通过服务端下发预设 DTB 时，先检查设备声明的
DTB 能力，并确认已部署的服务与 `ostool-service 0.3.0` 一样，先上传 DTB，再上传内核和归档。
旧版装载器没有声明该能力时，需先用固件树启动支持 DTB 的装载器。

网络下发的 DTB 仅替换本次启动的 EFI 配置表项，不写入 ESP。
它必须与固件树的 `/cpus/timebase-frequency` 一致，并通过固件 DT Fixup 与保留区校验。
固件没有提供 DT Fixup 协议时，`Fixup::open()` 返回 `NOT_FOUND`，上传接口返回
`422 dtb_prepare_failed`。取消该任务后，仍可创建使用固件树的新任务。
网络树的保留区与装载器已分配的页面冲突时，当前任务失败。需要在网络启动前保护的区域
应由固件提前预留，网络下发无法恢复已经被覆盖的内容。

若平坦地址内核的链接区间只有一部分被标记为 `no-map`，即使 EFI 已将镜像挪到其他物理页，
内核的链接地址仍可能与剩余 RAM 的恒等映射冲突。排查时应同时比对 `elf_loaded` 的物理范围、
内核链接地址和 `no-map` 区间。HTTP 202 仅确认加载器开始交接，仍须检查实际内核串口输出。

固件树的普通静态保留区必须由 EFI 完整保护。固件树中的 `no-map` 可以描述 EFI 内存图
空洞中的设备地址。它与 EFI 描述符重叠的部分只允许未标记 `RUNTIME` 的 `RESERVED` 页。
固件装载 axloader 映像、执行文件系统服务和分配内存时都可能使用 `CONVENTIONAL` 页。
需要跨这些阶段保留的数据必须由固件提前预留。

RISC-V 主映像的零初始化段为 DTB 预留 16 MiB，为 EFI 内存图预留 128 KiB，计入装载时的内存占用。
axloader 在映像内接收网络树、校验结构和执行 DT Fixup，随后重新读取 EFI 内存图。
固件请求扩容时，装载器在原缓冲区内扩大可写范围。
修正完成后，axloader 与 someboot 使用相同的规则读取根节点下唯一的 `cpus` 节点，
要求 `timebase-frequency` 唯一、非零且长度为 4 或 8 字节。
网络树的 `chosen` 若保留 `linux,initrd-start` 或 `linux,initrd-end` 中的任一属性，
上传会返回 HTTP 422。请移除旧地址并单独上传归档，或使用 ESP 中的归档。
安装前还会用 someboot 的算法对所有 `no-map` 区间按页对齐，合并重叠和相邻页。
合并后最多允许 128 段，包括 EFI 已保护的页和内存图空洞。

两种树均使用 someboot 的 EFI 描述符分类逻辑，保留固件表占用的内存，按内存属性表（MAT）
划分运行时区域，再将静态保留区叠加到当前 EFI 内存图上。预检分别计入仅支持不可缓存访问的
运行时 RAM 和可写回的 RAM。能否建立不可缓存映射由接管内核根据架构能力决定。
普通保留区也会把连续 RAM 切成多段。叠加保留区和 `no-map` 后，启动输入最多容纳 512 个描述符。
网络树超限时，上传返回 HTTP 422。固件树超限但时基和页面保护有效时，网络服务仍可启动。
未指定替代树的任务在 start 时返回 HTTP 422 和 `dtb_prepare_failed`，可取消后重新创建带 DTB 的任务。

装载 ELF 并准备交接后，axloader 在返回 HTTP 202 前再次读取内存图，按内核的实际装载范围
复核容量。插入内核描述符后，两端都先按物理地址排序，再处理 `no-map`。若内核把空闲区切成三段，内存图会多出两项。此时超限会撤销交接并返回 HTTP 422
和 `dtb_prepare_failed`。后续 EFI 分配、启动资源和平台映射仍以内核接管时的最终检查为准。

网络树的静态保留区先按页合并，再按 EFI 描述符边界拆分空闲页申请。即使最后一个元组才把前面的
区间连起来，申请结果也与排列顺序无关。申请记录最多 512 段，与内核内存图的描述符分别计数。装载器
用 `AllocateAddress` 将涉及的空闲页申请为 `EfiLoaderData`。全部申请成功后才为最终设备树
分配独立的 `ACPI_RECLAIM` 页，复制有效内容并安装配置表。
这是 axloader 与 someboot 配合的兼容路径。它只能阻止固件再次分配这些页，
无法替固件补齐[设备树规范 §3.5.4](https://devicetree-specification.readthedocs.io/en/latest/chapter3-devicenodes.html#reserved-memory-and-uefi) 要求的 EFI 内存类型。
EFI 内存图未描述的部分保留在树中，不会据此新增可分配 RAM。遇到运行时内存、
其他不兼容的占用或申请失败时，释放已申请的页并停止启动。内核接管后，
someboot 在分配内存前按树中的保留区和 `no-map` 约束处理这些页。

`snp::Network` 独占一个固件 SNP，由 smoltcp 提供 DHCP、IPv4、UDP 发现与 TCP，
广播和 HTTP 共用同一地址。RISC-V 计时使用 FDT 的 `/cpus/timebase-frequency`，
固件 RNG 不可用时停止发布身份。

产物为 `target/riscv64-unknown-uefi/release/axloader.efi` 和 `axloader-launcher.efi`。RISC-V 的两个映像共用入口重定位与链接脚本；launcher 复用共享 A/B 状态机。按第 1.2 节部署 A/B 时，`EFI/BOOT/BOOTRISCV64.EFI` 必须是 launcher，主映像位于 A/B 槽。直接执行主映像可以网络启动内核，但不启用槽位 OTA。

BananaPi 使用独立测试 U 盘的 FAT ESP，保留板载系统的启动文件。若 K3 固件树缺少串口中断、监管者 APLIC 或保留区描述，请先准备匹配的运行时 DTB，并确认客户端或服务端支持下发设备树。

DTB 的 UART 类型也必须准确。K3 控制台节点应包含 `compatible = "spacemit,k3-uart", "intel,xscale-uart"`、`reg-shift = <2>` 和 `reg-io-width = <4>`，与 [Linux K3 设备树](https://git.kernel.org/pub/scm/linux/kernel/git/torvalds/linux.git/tree/arch/riscv/boot/dts/spacemit/k3.dtsi) 一致。`ax-driver` 依此选择 `UartVariant::XScale` 并保持 IER.UUE 端口使能位。

仅声明为 `ns16550` 会选择标准 UART 行为，清除 IER 时可能关闭实际的 XScale 端口。`Fdt::prepare()` 的结构校验不验证设备描述与硬件是否一致，不能据此认定串口配置正确。

1. 使用第 1.1 节的 RISC-V 构建命令生成两个映像，按第 3 节的 `--fresh --target riscv64-unknown-uefi` 安装 A/B 布局，同步并卸载测试盘。
2. 通过 F2 Boot Manager 进入 UEFI Shell，执行 `map -r` 确认测试盘编号，再执行该盘的 `\EFI\BOOT\BOOTRISCV64.EFI`。
3. 确认 `loader_snp_dhcp` 后释放调试串口，由 ostool 会话完成身份绑定与文件传输。下发 DTB 时，检查 `loader_fdt_installed: source=http`，再按第 3.2 节核对目标输出。

无人值守启动和 OTA 重启要求固件优先启动测试 U 盘。先用 `map -r`、`vol` 确认 AXLOADER 测试盘，再用 `bcfg boot dump -v` 找到对应 USB 启动项，将其当前索引通过 `bcfg boot mv <USB索引> 0` 移到首位，保留板载 Linux 和 Shell 启动项。索引随枚举变化；配置后可通过断电重启检查启动项是否持久化，以及固件能否自动进入 USB launcher。

## 2. 设备控制

v7 把控制面放在设备上。三个原生 UEFI 目标通过共享 `snp::run()` 和 `snp::Network`
独占一个固件 SNP，由 smoltcp 提供 DHCP、IPv4、UDP 发现与 TCP。UDP `2998`
单向广播带 `serial_id` 与 `serial_ready` 的 `LoaderAnnouncement`，TCP `2999`
接受 HTTP 请求；MAC、公告和 HTTP 共用同一网卡与 DHCP 地址。设备不发现、
轮询或下载 ostool-server 的资源，也不维护旧 discovery、poll 或 OTA 兼容入口。

### 2.1 发现与代次

每次固件启动都会生成新的 `boot_epoch`。调用方先读取 `GET /api/v1/status`，随后在所有 boot、serial 和 OTA mutation 中携带相同的 `X-Boot-Epoch` 与 `X-Axloader-Protocol-Version: 7`；旧代次返回 `409 boot_epoch_mismatch`。GET 状态查询可以不带协议版本头。广播只用于发现，有设备地址的直连调用方不依赖 ostool-server。

```mermaid
sequenceDiagram
    participant L as axloader/OVMF
    participant C as 直连工具或 ostool-server

    L-->>C: UDP 2998 LoaderAnnouncement（可选转发）
    C->>L: GET /api/v1/status
    L-->>C: LoaderDeviceStatus、boot_epoch、serial_id 与参数
    C->>L: POST /api/v1/serial/continue（v7、bound 或 direct）
    C->>L: HTTP 修改请求、X-Axloader-Protocol-Version 与 X-Boot-Epoch
```

本地服务端联调只把测试环境中的设备地址映射到 QEMU `hostfwd` 端口。ostool-server 随后通过真实 HTTP 连接操作客户机中的 axloader，测试夹具不替设备生成响应。

### 2.2 启动事务

`http_session::BootController` 保存单个内存事务，并使用 v7 `DeviceBootJob`、`DeviceBootImage` 和 `DeviceBootStatus`。`GET /api/v1/status` 附带类型化 `boot_capabilities`（`dtb`、`max_kernel_bytes`、`entry_el`）；`DeviceBootJob` 包含 `boot_id`、`kernel` 以及可选的 `initramfs`、`dtb` 与 `cmdline`；`DeviceBootStatus` 通过 `dtb_received` 反映 DTB 接收状态。`arch`、`image_format` 和 `entry_symbol` 不属于请求，携带这些字段的 JSON 因 `deny_unknown_fields` 被拒绝。同一启动 ID 与相同清单重试返回当前状态；冲突清单或并发事务返回 `409 boot_job_busy`。

| 接口 | 行为 |
| --- | --- |
| `POST /api/v1/boot/jobs` | 提交启动 ID、内核长度和 SHA-256，以及可选 cmdline/initramfs/dtb；不传架构、格式或入口 |
| `GET /api/v1/boot/jobs/{id}` | 查询接收、ready 或 failed 状态、`dtb_received` 及首个错误 |
| `PUT /api/v1/boot/jobs/{id}/kernel` | 定长上传内核并核对 `X-Image-Sha256` |
| `PUT /api/v1/boot/jobs/{id}/initramfs` | 上传清单声明的可选归档 |
| `PUT /api/v1/boot/jobs/{id}/dtb` | 上传清单声明的可选 DTB（上限 2 MiB）；不支持目标返回 `409 dtb_unsupported` |
| `POST /api/v1/serial/continue` | 携带 `X-Boot-Epoch`、`serial_id`、`binding_id` 和 `bound/direct`；相同请求幂等，`bound` 需要当前串口身份就绪 |
| `DELETE /api/v1/serial/bindings/{binding_id}` | 撤销当前启动的绑定令牌并恢复身份帧 |
| `DELETE /api/v1/boot/jobs/{id}` | 释放当前事务；failed 事务同样可通过 DELETE 释放 |
| `POST /api/v1/boot/jobs/{id}/start` | 在本机唯一解析实际载荷，核对 `X-Serial-Binding`，成功写完 `202 ready_to_handoff` 后才交接 |

原生 UEFI（`x86_64`、`loongarch64`）保留 ACPI，并仅在 `ExitBootServices` 前通过 `PreparedHandoff::prepare_with_dtb()` 发布可选 FDT（`FDT_TABLE_GUID`、`EfiACPIReclaimMemory`）；LoongArch `arceos-efi`（post-EBS）保持 `boot_capabilities.dtb = false`，不接受 DTB。

RISC-V 声明 `dtb` 后，先传内核或归档会返回 `409 dtb_not_uploaded`。上传设备树也要设置
`X-Image-Sha256`。重传相同内容不会重复申请页面。

- 接收请求正文时，长度不符返回 `422 image_size_mismatch`，接收层报告内存不足（`BodyReadError::OutOfMemory`）时返回 `422 image_load_failed`。发生 I/O 错误时，装载器记录 `image_receive_failed` 并中止连接。
- 收齐 DTB 后，若设备树无效、时基不符、保留区冲突，或 EFI 无法分配保留页或设备树副本所需的页面，装载器返回 `422 dtb_prepare_failed`。该任务不能改用旧树继续启动。

任务失败后，针对同一任务的上传或启动请求会重放首个错误。任务取消或进入失败状态时，axloader 恢复原表并释放本次申请的页。恢复失败时保留仍可能在使用的页并阻止新任务。

x86_64 的本地目标使用 machine `62` 和 `__x86_64_efi_pe_entry`，原生 LoongArch64 使用 machine `258` 和 `efi_pe_entry`，RISC-V64 使用 machine `243` 和 `efi_pe_entry`。这些值由设备 `TargetSpec` 持有，状态 `arch` 只用于显示和诊断；主机不据此做准入。当前提供三种原生 UEFI 前端，并保留 LoongArch64 `arceos-efi` 前端。`someboot::handoff::PreparedHandoff` 将 cmdline 编码为带 NUL 的 UCS-2 EFI LoadOptions，并为可选 initramfs 注册 Linux EFI `EFI_LOAD_FILE2_PROTOCOL` 提供者。内核与归档各限 256 MiB，DTB 上传上限 2 MiB，固件修正后的树最多为 16 MiB。请求头上限 4 KiB，启动清单正文上限为 9214 字节，可容纳 4095 字节的可打印 ASCII 命令行及其 JSON 转义。只接受定长请求体。上传、GET 状态和 OTA 状态不受串口门禁限制；没有隧道需求的调用方必须显式使用 `direct` continue。

LoongArch 原生请求只传文件字节。`target::LOONGARCH64_UEFI` 提供本机 machine、
`efi_pe_entry`、装载/链接地址与允许的 `R_LARCH_RELATIVE` 策略。
`ElfImage::parse()` 在 start 中只执行一次，拒绝错误 machine、缺失或不可执行入口、
重叠/溢出 `PT_LOAD` 和不支持的 RELA/RELR，并把 machine 实际值与期望值、本地要求的
符号写入错误消息。复制前清零完整分配范围，复制后刷新 LoongArch 指令缓存。目标入口
仍须自行应用重定位并调用 `ExitBootServices`。

原生 RISC-V 与 LoongArch 的 ELF 保留 `__rela_dyn_begin` 和 `__rela_dyn_end`
边界符号。`ElfImage::parse()` 按这两个符号预检所声明的已装载 RELA 字节，检查完整记录、
类型、符号索引、可写目标及表自身保护；缺少边界或范围无效时拒绝启动。
section header 的重定位节检查同时保留。符号表属于输入元数据，不能代替执行端的
检查：someboot 按 PC 相对指令取得的 linker 地址重新检查实际表，目标必须落在
运行中的数据/RELRO 范围且不覆盖表，并排除启动栈及启动记录，整表通过后才写入。元数据与实际表不一致时，
仍不能绕过该检查；非法表从 EFI 入口返回 `LOAD_ERROR`。

原生网络只要求固件提供可用 SNP，不需要固件 IP4、UDP4 或 TCP4 协议。
`Network::open()` 按候选网卡获取 DHCP 地址，每卡最多等待 30 秒；失败时先完成
NIC 停稳，再尝试下一卡。整轮遇到 DHCP 超时或无链路时，间隔 2 秒重新轮选，
收发失败时停止该卡的通信，继续回收发送缓冲并执行 `Shutdown` 和 `Stop`。
确认停稳后可继续轮选。缓冲归属不明、回收超时或停卡失败时保留缓冲并复位。
选定接口后创建启动身份，服务期间不自动搬移事务。
`loader_snp_open` 报告实际网卡，`loader_snp_dhcp` 报告 smoltcp 取得的地址。
串口身份要求能从 ConOut 唯一选择 UEFI SerialIo 并读取线路参数；没有 SerialIo、参数或唯一匹配时输出
`loader_serial_probe` 和 `loader_serial_unavailable`，状态保持 `ready=false`，
不得伪造 115200 串口。三个目标都优先使用固件 RNG；x86_64、LoongArch64
在缺失时保留平台身份回退，RISC-V 则停止发布身份。

Loong QEMU profile 添加 `virtio-rng-pci`，供固件提供 RNG；Virtio 网卡和 RNG
都使用空 `romfile`，由 Loong 固件提供驱动。smoltcp 通过 SNP 收发以太网帧，
不依赖固件 `TcpDxe` 或 Hash2 生产者。

测试可通过成对的 `--firmware-code`、`--firmware-vars` 指定临时固件；缺一项
立即报错。Loong CODE/VARS 会复制到本次 artifact 目录并按需补零到 16 MiB，
源文件不变。

v7 设备必须与发送 v7 头和 `X-Serial-Binding` 的 ostool CLI/server 配套，板卡
ESP/U 盘中的 `axloader.efi` 也要更新到同一版本。启动返回
`409 serial_binding_required` 时，检查当前 `serial_id` 是否已完成 `bound` 或
显式 `direct` continue；无需串口隧道时使用 `direct`。

设备控制错误统一为顶层 `{code,message}`。上传长度或摘要失败、ELF/装载失败及
handoff 准备失败进入 `failed`，保留首个错误并释放 kernel/initramfs 大缓冲；
failed 事务的后续 PUT/start 返回同一 `422`，GET 返回 `200 failed`，DELETE
后释放。epoch/binding 不匹配、文件未齐和未知 ID 是非终态，不破坏事务。

所有 HTTP 前端（UEFI 原生、LoongArch `arceos-efi`、AArch64 `arceos-direct`）都经 `http_session` 在 body 读取和状态修改前按 v7 版本、epoch/trial、当前 ID 与
failed 状态依次检查。旧 epoch 即使指向 failed job 也先返回
`409 boot_epoch_mismatch`；当前 epoch 的 failed PUT/start 即使携带错误或超大的
新长度，也直接重放首个 `422`，不扩展或保留恢复缓冲。只有这些检查通过后才验证
声明长度、摘要并读取/分配 body。

`BootController::prepare()` 返回拥有装载镜像和 handoff 载荷的 `BootExecution`。
原生 UEFI 路径只有在 `202 ready_to_handoff` 完整发送并收到 TCP ACK 后才进入
终结 `Boot` 分支。`snp::connection::Connection::finish()` 在入口及每次推进网络后，
先处理收包和发包阶段产生的 DHCP 事件，再确认 DHCP 地址有效、TCP 状态为 `Established` 或 `CloseWait`，再判断发送队列为空。
正常半关闭连接可以继续接收并确认响应；RST、租约丢失或发送超时会显式撤销本次交接，
保留 ready job 供同一 ID 重试。响应确认后才进行有界 FIN 交换，不以 FIN 是否完成
代替 ACK 证明。上传正文未收齐时，正常 FIN 对应 `image_size_mismatch`，
RST 和接收超时对应 `image_receive_failed`。LoongArch axstd/arceos-efi 前端保持其运行时发送与交接流程。

确认响应后，原生 UEFI 装载器停止接收请求，停稳 SNP，释放网络对象、串口计时器和
`BootController` 持有的上传缓冲区。`BootExecution` 持有目标映像和交接租约，直至内核接管或返回。
LoongArch axstd 路径在运行时停稳前释放服务器、OTA 和连接对象。`202` 只表示准备完成，不表示内核
已经成功运行。

### 2.3 OTA 事务

本节的 launcher/A/B 部署适用于 x86_64、LoongArch64 和 RISC-V64。`OtaDisk` 按设备本地 `TargetSpec` 检查 EFI machine，RISC-V 为 `0x5064`；不接受其他架构的 EFI 映像。

OTA 实现集中在 `boot/axloader/src/ota/`。`state.rs` 维护纯状态机与记录编解码，`disk.rs` 独占 ESP 文件访问，`runtime.rs` 的 `OtaController` 负责当前运行槽、上传失败原因和确认操作。该分层让宿主测试可以验证状态机，同时把 UEFI I/O 限制在目标专用模块。

| 接口 | 行为 |
| --- | --- |
| `GET /api/v1/ota/status` | 返回运行槽、稳定槽、待试 ID、来源和最近结果 |
| `PUT /api/v1/ota/image` | 流式写非活动槽，核对长度、SHA-256、PE/COFF 和 UEFI LoadImage 后重启 |
| `POST /api/v1/ota/confirm` | 仅由匹配升级 ID 与来源的待试槽提交为稳定槽 |

EFI 镜像上限 32 MiB。待试槽确认前拒绝内核启动；启动失败、掉电或复位后，启动器清除未确认槽的可信摘要并回到稳定槽。替换当前架构的 EFI/BOOT launcher 仍有断电窗口，安装时必须准备外部恢复介质；迁移模式另保留旧装载器备份。

## 3. 安装与本地验证

三种原生架构均支持全新安装，只有 x86_64 支持从旧布局迁移。
文中的 `target/` 是默认产物目录。安装脚本按 Cargo 元数据定位本次构建的
装载器和启动器，支持 `CARGO_TARGET_DIR` 和 `build.target-dir`。

```bash
# 全新安装：不要求 ESP 中存在旧 BOOTX64.EFI
./boot/axloader/scripts/build-install-efi.sh \
  --fresh --device /dev/sdb1

# LoongArch64 全新安装
./boot/axloader/scripts/build-install-efi.sh \
  --fresh --device /dev/sdb1 --target loongarch64-unknown-uefi

# RISC-V64 全新安装，K3 的运行时 DTB 可通过 HTTP Boot 下发
./boot/axloader/scripts/build-install-efi.sh \
  --fresh --device /dev/sdb1 --target riscv64-unknown-uefi

# 迁移已有装载器：把旧 BOOTX64.EFI 保存为 A
./boot/axloader/scripts/build-install-efi.sh \
  --device /dev/sdb1
```

`--fresh` 在 ESP 上创建 `EFI/AXLOADER/A.EFI`、`B.EFI`、两份状态记录和
当前架构的 `EFI/BOOT` launcher。x86_64 使用 `BOOTX64.EFI`，LoongArch64
使用 `BOOTLOONGARCH64.EFI`，RISC-V64 使用 `BOOTRISCV64.EFI`。A、B 初始是同一份新装载器，A 稳定启动，
首次启动不需要试运行确认。ESP 中若已有当前架构的 EFI/BOOT launcher，脚本只把它保存为
同名的 `.PREVIOUS.EFI`，不纳入自动回滚。迁移模式要求旧 launcher，将其保存为
同名的 `.ORIGINAL.EFI`，并让 B 首次作为待试槽。
两种模式都拒绝覆盖已有 `EFI/AXLOADER` 文件；首次替换 launcher 仍须准备外部
恢复介质。

LoongArch64 与 RISC-V64 的首次原生安装必须使用 `--fresh`。从 legacy ArceOS LoongArch loader 迁移到 native loader 时，
A/B 均写入 native loader，旧 `BOOTLOONGARCH64.EFI` 只保存为
`BOOTLOONGARCH64.PREVIOUS.EFI`，不进入 OTA 回退槽。

QEMU 验证使用真实 FAT 磁盘、OVMF VARS 和 SLiRP `hostfwd`。`tools/axbuild/src/test/ota/ota_qemu.rs` 属于宿主测试编排层，负责创建 ESP、启动 QEMU、调用设备 HTTP 接口并跨多次启动复用同一磁盘。

### 3.1 执行链

`test qemu` 先运行 axloader 宿主测试，检查 UEFI 目标并构建 release 产物。RISC-V 的 `esp_qemu::test()` 为每次启动创建独立的只读 ESP 和可写的固件变量副本，关闭虚拟网卡，由 EDK II 启动 `BOOTRISCV64.EFI`。

三种架构的 `test_direct_ota()` 在构建后执行网络启动测试。加上 `--server-only` 时，
测试只走服务端指定升级 ID 的 A/B 升级与确认流程，跳过本地 ELF 和内核上传。
请求由 `axbuild` 直接发给虚拟机，无需运行 ostool-server。

1. 准备 ArceOS 命令行和 initramfs 测试内核。x86_64 还准备 Starry、AxVisor guest ELF 与归档。
2. 把启动器、A/B 槽和双状态记录写入真实 FAT 镜像。
3. 用 `hostfwd` 调用客户机 TCP `2999`，先读取状态并完成 `bound/direct` continue，再覆盖直连启动、OTA、重启确认和回滚。真实 UDP 广播需要隔离 TAP 或实机验证。
4. 在五种可选载荷组合中观察启动后的内核输出。
5. x86_64 继续上传 Starry 和 AxVisor guest 载荷。LoongArch64 和 RISC-V64 直接启动 ArceOS 内核。

该流程不会安装 systemd 服务，不会修改 runner、板卡配置或实体设备。x86_64 需要 `qemu-system-x86_64`、KVM；LoongArch 使用 `qemu-system-loongarch64`、`virt`、`la464`、TCG、Loong UEFI CODE/VARS 和 `BOOTLOONGARCH64.EFI`。RISC-V 使用 `qemu-system-riscv64`、`virt,acpi=off` 和 EDK II。三种架构的网络测试都由宿主侧 `fatfs` 创建真实 FAT ESP。

### 3.2 成功判据

RISC-V 的 `check_serial()` 检查完整串口记录，任何一次内核 panic 都会使测试失败。平坦地址启动要求装载偏移为零，并验证启动资源、命令行和 initramfs。高地址启动要求非零偏移、串口重新绑定和 EFI `GetTime()` 调用成功。非法重定位用例必须先进入内核并返回 `EFI_LOAD_ERROR`，再由固件报告 `Load Error`。装载器提前拒绝 ELF 会使该用例失败。

网络启动测试必须到达目标内核，`ready_to_handoff` 只表示 axloader 已准备交接。五种组合分别验证无附加载荷、仅 cmdline、仅 initramfs、两者都有和 ESP initramfs 回退。

原生 QEMU 测试通过 `qemu-snp-receive-error` 在隔离网卡的首次接收时注入一次
`DEVICE_ERROR`。测试要求同一次启动中出现真实的 DHCP 超时，并在恢复链路后通过
另一张网卡读取 OTA 状态。LoongArch CI 还保留独立的 `arceos-efi` 脚本测试。

202 资源所有权回归使用仅 QEMU 测试构建启用的 `qemu-fail-202-write` feature。
它对固定测试 boot ID 的前两次真实 prepare 结果分别注入响应写失败，以及响应确认前的
smoltcp socket 复位；测试要求已关闭的连接拒绝交接并保留 ready job。
随后使用同一 ID，在请求发送后通过 `shutdown(Write)` 正常半关闭客户端，检查响应
确认后目标能够执行。生产构建完全编译掉注入分支且 HTTP 不能开启。三种架构的网络测试还分别上传
错误 machine、缺失本地 EFI 符号、不可执行入口和坏段范围
的 ELF，要求 `422`、failed 可 GET，以及后续 PUT/start 重放首错；随后正确 ELF
仍须完成真实启动。

- 基础场景输出 `Hello, world!`。
- cmdline 场景输出精确的 `HOST_CMDLINE`。
- initramfs 场景输出 `HOST_INITRAMFS_PASSED`。
- initramfs 回退场景不上传归档，验证已校验槽位忽略 ESP 中遗留的 `kernel.elf`，同时仍能读取 `EFI/BOOT/initramfs.cpio`。RISC-V 还会放入无效的 `board.dtb`，验证该文件不影响网络启动。
- RISC-V 的 `check_dtb_rejection()` 要求内核先于已声明的 DTB 上传时返回 `409`，无效树返回 `422`。后续内核上传须重放原错误，取消后才能继续启动新任务。
- RISC-V 组合用例在 QEMU 导出的设备树中增加一页 `no-map` 保留区。取消就绪任务后，再次上传同一棵树，从每次操作后的 EFI 内存图检查同一页依次为 `EfiLoaderData`、`EfiConventionalMemory`、`EfiLoaderData`。同时核对原 EFI 表项已恢复，以及内核打印的保留区范围。测试构建单独启用 `qemu-dt-fixup`。仅当 EDK II 缺少两种 DT Fixup 协议时，该测试直接使用同一虚拟机配置生成的树，不修改其内容。正式构建仍要求固件提供协议，实际修正路径需在板上验证。
- Starry 必须运行归档中的 shell 脚本，检查 cmdline 参数并完成文件写读，输出完整行 `STARRY_AXLOADER_USERSPACE_PASSED`。
- AxVisor 必须消费宿主归档中的 builtin 配置和 Linux 镜像，按宿主参数 `axvisor.vm_start=1` 启动客体；测试等待管理 shell 后执行 `vm console 1`，客体脚本完成同样检查后输出完整行 `AXVISOR_GUEST_AXLOADER_USERSPACE_PASSED`。
- LoongArch 必须从 HTTP loader 直接进入 ArceOS，并观察目标执行输出；`ready_to_handoff`、loader 网络状态或 AxVisor 宿主 banner 都不能替代目标结果。
- OTA 场景复用既有上传和启动轮次，验证坏摘要、短请求、提交后响应写入失败或连接复位仍自动试启动、未确认复位回滚、确认持久化和再次启动。

`ota_qemu::payloads::OsPayloads` 只负责准备 OS 载荷，复用 `boot_smoke()` 的真实 HTTP 上传、校验和串口门禁。构建在 `AXBUILD_NO_SNAPSHOT=1` 子进程中调用现有 `cargo xtask starry/axvisor build`，前后逐字节核对保存的命令快照，保留用户默认选择；不修改多线程父进程的全局环境。成功行不出现在 cmdline 原文中，命令行回显不能替代实际执行。每次运行在 `target/axbuild/axloader/qemu/x86-*` 保留 ESP、VARS、历次串口和 stderr；提前退出或超时也保留。测试应根据具体失败阶段报告 HTTP、网络、磁盘或内核交接错误，不能用重试掩盖确定性失败。

`cargo xtask axloader build --target loongarch64-unknown-uefi --release` 使用自定义目标构建
LoongArch 原生 EFI 镜像，转换 ELF 并校验最终的 PE 文件。
CI 的 `test-axloader-loongarch64-native-uefi` 与本地验证使用同一条命令
`cargo xtask axloader test qemu --target loongarch64-unknown-uefi`。该测试使用支持 SNP
的 Loong UEFI CODE/VARS 固件，验证 HTTP v7、真实 FAT、OTA 回滚与确认，并检查
ArceOS 输出的 `HOST_CMDLINE` 和 `HOST_INITRAMFS_PASSED`。标准 QEMU 即可运行。
旧版 `arceos-efi` 后端由独立的 `test-axloader-loongarch64-efi` 调用 `loong-qemu-smoke.py` 验证。

legacy `scripts/loong-qemu-smoke.py` 继续保留用于旧 axstd loader 回归，但不再
代表 native loader 的 CI/验收入口。SLiRP `hostfwd` 只证明 HTTP；真实 UDP 广播
需要隔离 TAP 网络或实体板卡。

当前 native Loong QEMU 结果不构成实体 LoongArch 硬件验收。实体板卡通过
`.github/ci/checks/arceos.toml` 中的 native firmware 用例直接启动 ArceOS：

```bash
cargo xtask arceos test board \
  --board loongson-3a6000-ll --test-case http-boot
```

RISC-V QEMU 用例使用 `qemu-system-riscv64` 和 EDK II 的 CODE/VARS 固件。可用
`--firmware-code` 和 `--firmware-vars` 指定本地固件。网络用例直接使用固件配置表中的设备树，
并在同一块 FAT 镜像上验证内核启动、升级试运行、未确认回滚和确认持久化。
带响应故障注入的构建产物隔离在 `target/axbuild/axloader/qemu-build`，
正式安装只使用 `cargo xtask axloader build` 生成的文件。

RISC-V 使用共享 SNP/smoltcp 启动接口。检查内核交接时，结合
`loader_snp_open`、`loader_snp_dhcp` 日志确认网卡与地址，再核对启动资源、命令行、initramfs
和目标程序输出。ArceOS smoke 的对应标记为 `BOOT_RESOURCES_PASSED`、
`HOST_CMDLINE: axloader.cmdline=qemu-direct`、`HOST_INITRAMFS_PASSED` 和 `Hello, world!`。
Starry 的用户态验证方法见本节的归档脚本与成功行说明。

RISC-V 复用 `ota::State` 和 `OtaController` 的 A/B 升级流程。可通过上传非活动槽、
确认待试槽后重启，以及未确认时重启，分别检查升级、确认持久化和回滚；结合
升级 ID 与稳定槽摘要确认实际启动的映像。错误摘要、无效 EFI、错误 machine
和短请求体用于检查上传拒绝路径。短请求必须收到 `422 image_receive_failed`，
状态中的 `last_failure_reason` 必须为 `short_image_upload`，稳定槽不变且没有待试升级。RISC-V 和 LoongArch 的原生装载器自行重定位，
OTA 在提交待试记录前要求 `ImageBase` 为零且 PE 基址重定位目录为空。
即使摘要正确，不满足此要求的镜像也会收到 `422 invalid_ota_image`。
`OtaController::finish_update()` 持久提交升级后，
`snp::run()` 通过 `reboot_pending()` 保证重启；HTTP `202` 的写入或确认失败不撤销
提交。上传方未收到完整响应时，应等待新 `boot_epoch`，核对升级 ID、运行摘要及
`trial`，再确认试运行，不能仅凭连接中断判定上传失败并重复下发。

验证 ostool-server 自动调度时，通过管理接口上传镜像并创建板卡升级任务，
由服务端执行镜像下发和确认。正常升级的任务状态依次为
`queued → downloading → staged → confirming → succeeded`；设备的升级 ID、
稳定槽摘要及重启后的状态可用于核对结果。普通 session 占用板卡期间会暂停下发，
无人值守重启按第 1.5 节配置 USB 启动项。

### 3.3 升级到 v7

v7 是破坏性切换，运行时不接受 v2 至 v6 manifest、旧 discovery/poll 路由或旧
arch/format/entry 字段，也不提供“仅用于 OTA 升级”的桥接。切换前先暂停新 session
和 OTA 任务，完成或取消活动旧 OTA 并确认设备退出 pending/trial；随后停止旧
server，按部署要求人工整理旧配置和 OTA 观测缓存，备份后安装新的 v7 axloader，
再部署配套 CLI/server 并重新发现设备。

旧 `boot.boot_arch`、旧配置 kind 和已删除的 loader network 字段不会自动迁移。
保留的 `jobs.json`、OTA 镜像和有效回滚记录不由 loader 删除。安装失败时按
现有外部恢复介质流程恢复稳定槽；不得让新 server 通过旧协议把旧 loader
升级到 v7。

## 4. 故障定位

诊断从设备状态和稳定日志标记开始。广播失败与 TCP 监听失败的影响不同，持久状态损坏也不能按普通网络错误处理。

### 4.1 网络路径

下表把常见日志或 HTTP 结果映射到最先检查的边界。

| 现象 | 优先检查 |
| --- | --- |
| `loader_snp_candidate_open_failed` | 候选 SNP 是否可打开，并检查对应的 start、initialize 或 receive filters 错误；初始化后不会仅凭 `MediaPresent` 跳过 DHCP，以便等待 PHY 协商 |
| `loader_snp_retry` | 本轮候选存在 DHCP 超时或无链路，稍后重新轮选；检查链路和 DHCP 服务 |
| `loader_snp_unavailable` | 初始化未能取得可用网卡，且不能按临时网络故障重试；检查时钟和候选网卡错误 |
| 没有 `loader_snp_dhcp` | SNP 链路、DHCP 服务和网络隔离配置；地址由 smoltcp 获取 |
| `loader_snp_dhcp_lost` | DHCP 租约与链路，当前连接会取消，地址恢复后重新访问 |
| `loader_http_response_failed` | 响应写入、TCP 状态和 ACK 是否完成；RST、租约丢失或超时后可用同一 ready job 重试 |
| `loader_snp_stop_failed` | NIC 和已提交发送缓冲是否停稳；失败时 loader 保留所有者并复位 |
| UDP 公告不可达 | UDP `2998` 的广播路由；公告是可选发现路径，有设备 IP 时仍可直连 |
| `serial_binding_required` | 先读取当前 `serial_id`，通过 `POST /api/v1/serial/continue` 完成 `bound` 或显式 `direct` continue，再在启动请求中携带返回的绑定令牌 |
| `serial` 为 `ready=false` | 检查 UEFI `ConOut` 或 axstd EFI console 是否可用，再读取新的 `serial_id` 和 `boot_epoch` |
| `409 boot_epoch_mismatch` | 重新读取 `/api/v1/status` 并使用新的启动代次 |
| 上传被拒绝 | `Content-Length`、`X-Image-Sha256`、清单长度和当前事务 ID |

原生 UEFI 交接前，`snp::Network::close()` 必须停稳 NIC。`snp::device::Device`
保留固件已提交的发送缓冲，直到 `GetStatus` 返回原指针；关闭失败时保留所有者并复位。
网络对象和串口 beacon 在目标入口前释放，Boot Services 仍保持存活，由目标自行退出。
退出 Boot Services 后不能继续调用固件网络或控制台服务。

### 4.2 启动与恢复

`ready_to_handoff` 后失败时检查 ELF 入口、EFI LoadOptions 和 Linux EFI initrd provider。OTA 复位循环则先读取两份状态记录的代次与校验和，再核对当前槽文件摘要。

| 现象 | 优先检查 |
| --- | --- |
| cmdline 缺失 | 清单字段、`PreparedLoadOptions`、someboot 的 EFI image handle 与命令行优先级 |
| initramfs 缺失 | 清单是否声明归档、上传状态、`LoadFile2` 提供者是否在 ExitBootServices 前读取 |
| 待试槽重复回滚 | 升级 ID、`OtaSource`、运行摘要和确认请求是否匹配 |
| 两份状态均无效 | 停止自动启动，使用备份的原装载器和外部介质恢复 |

当前 OTA 只用 SHA-256 检查传输一致性，适用于可信隔离实验网。MAC 绑定不构成认证；以后引入内核验签时，应先让两槽执行同一验签策略并验证拒绝路径。

LoongArch 交接的资源容量与存活对象分开管理。等待下载的 axloader 继续保有声明容量；
普通目标没有资源计划时，只保留当前镜像、未消费归档及显式存活分配。旧镜像、栈、
页表和逐核区在目标安装自身执行环境并绑定 CPU-local 后才回收，随后才初始化普通分配器。
`someboot::handoff::SealedHandoff::publish()` 在运行时停稳后的无分配窗口发布最终快照，
持有交接守卫，直到目标接管或返回。
initramfs 解包借用结束后通过唯一所有者归还完整页；冻结的平台 map 不再修改。
机制、内存分类与失败边界见[启动内存回收设计](https://github.com/rcore-os/tgoskits/blob/dev/docs/design/someboot-boot-resources.md#4-启动内存回收)。

LoongArch 实机退出 UEFI 时，固件 runtime/MMIO 描述符可能多于 32 项。
虚拟地址映射复用 128 KiB 静态缓冲，保留原始 descriptor 大小、版本和扩展字节；
不在退出服务后因固定 32 项容量溢出而 panic。启动故障仍需以对应 EFI 的实机日志
定位，QEMU 通过不能替代物理网卡和本机固件验证。
