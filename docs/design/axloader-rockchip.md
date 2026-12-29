# axloader 共享启动流程与 Rockchip 内存启动

## 1. 两段启动

第一段沿用板上的 U-Boot 和现有板卡服务。宿主按当前租约发送 axloader 和该板的设备树，U-Boot 在 RAM 中执行 axloader。第二段由 axloader 读文件、通过网络取得内核、检查装载范围，再让目标内核接管。板卡释放后，下一次仍能走原启动流程。

### 1.1 本次验收

首批板型为 ROC-RK3568-PC 和 OrangePi-5-Plus。两板保持板载 U-Boot 不变，仅由原 U-Boot 选择装载器 FIT 与初始板级 DTB 装入 RAM 并设置临时变量；不刷写存储、不持久化环境变量、不引入 U-Boot 菜单、不修改目标 OS 代码、不新增 CI 工作流，也不执行 fsck。两板构建预设均启用 `direct-el2`，在非 VHE EL2 上运行并直接向目标交接 EL2；`qemu-aarch64` 预设继续运行在 EL1。

每块板须在同一租约中依次留下文件、网络传输和第二内核三段证据：先由 axloader 通过 `open_readonly_volume()` 以严格只读方式打开板卡 TOML 指定的普通文件（遇到脏 ext4 卷直接中止，不回放日志、不写盘），输出分区、路径、长度与摘要；再按显式传输模式（默认 `--transport session` 复用现有 `ostool-server` 会话文件与串口 `AXFETCH`，或 `--transport direct` 走可路由 HTTP v7）完成载荷取得与校验；最后由第二内核完成验收输出。默认内置 `arceos-helloworld` 载荷须输出带本轮 `axloader.run_id=` 的 `HOST_CMDLINE:` 与 `Hello, world!`；通过 `--kernel` 传入自定义未压缩可重定位 AArch64 `Image` 时，须在 `runtime_handoff_devices_stopped` 之后匹配 `--success-regex`。仅设备枚举、获得 IP、返回 HTTP 202 或打印跳转地址都不能判定通过。

本次以网络传送载荷、文件系统独立读通为最小闭环。板上不预装内核文件，不落盘缓存上传内容，不改 U-Boot 环境或启动顺序，不写 A/B 槽。安装、升级、断电恢复和持久启动策略单独设计。UEFI 原生路径保留 ACPI，并仅在 `ExitBootServices` 前接受可选 FDT；LoongArch `arceos-efi` 在 post-EBS 阶段不接受 DTB。任意外部非标准镜像或压缩载荷不在此兼容范围内，未验证目标不在本文宣称通过。

### 1.2 方案选择

基线 `d46ff9cc2b` 的 [axloader 入口](../../boot/axloader/src/main.rs) 有原生 UEFI 与 LoongArch ArceOS EFI 两类实现。两板都已有 U-Boot 交付路径，见 [ROC 配置](../../tests/system/axvisor/board/roc-rk3568-pc/linux/board-roc-rk3568-pc.toml) 和 [OrangePi 配置](../../tests/benchmarks/starry/block-rw-bench/board-orangepi-5-plus.toml)。板池提供两种租约，驱动和网络可达性必须另证。

| 选择 | 能力与代价 | 决定 |
| --- | --- | --- |
| 沿用 U-Boot 直接启动目标 | 环境成熟，但文件和网络都可绕过 axloader | 保留为回退路径 |
| 让 U-Boot 执行 EFI 应用 | 可复用部分 ELF 逻辑，但两板的 TCP4、UDP4、串口与文件协议束均无实证，还依赖固件设备栈 | 不作为板级前提 |
| 自建裸机网络栈和文件系统 | 镜像可以较小，需再次维护中断、DMA、分区和关闭顺序 | 舍弃 |
| 单核 ArceOS 装配 axloader | 复用动态平台、VFS、网络和终止交接，额外成本为一次运行时初始化及内存中的镜像副本 | 采用 |

启动行为按 [U-Boot 的 bootm 和 FIT 约定](https://docs.u-boot.org/en/latest/usage/cmd/bootm.html) 与 [AArch64 直接启动约定第 2、4 节](https://docs.kernel.org/arch/arm64/booting.html) 核对。实际固件命令和设备树由租约对应的板卡配置提供。不以客户机裁剪过的 DTB 替换实板 DTB。

## 2. 职责边界

运行环境决定装载器从哪里取得文件、网络连接与内存。目标交接方式决定下一个内核如何取得这些资源。同一个 ArceOS 环境可以在龙芯上传递继承的 EFI 状态，也可以在两块 Rockchip 板上直接交付设备树。

| 当前调用方 | 运行环境 | 镜像来源 | 目标契约 |
| --- | --- | --- | --- |
| x86_64、LoongArch 原生装载器 | UEFI | HTTP v7 | ELF；保留 ACPI，仅在 EBS 前接受可选 FDT |
| RISC-V 本地装载器 | UEFI | ESP | ELF，内核从同一介质读可选参数和归档 |
| LoongArch ArceOS 装载器 | ArceOS (`arceos-efi`) | HTTP v7 | 固定位置 ELF，post-EBS 继承 EFI 状态，不接受 DTB |
| QEMU AArch64 内存装载器 | ArceOS (`arceos-direct`) | HTTP v7 | EL1，未压缩可重定位 ARM64 `Image`，可选 DTB 与 `initramfs` |
| RK3568、RK3588 内存装载器 | ArceOS (`direct-el2`) | 会话拉取或 HTTP v7 | 非 VHE EL2，未压缩可重定位 ARM64 `Image`，可选 DTB 与 `initramfs` |

公共库使用 `no_std` 和 `alloc`，只处理协议、镜像结构与状态转换。环境适配器依赖公共库。平台装配选择实际目标，公共业务无须按架构或板名分支。按 Stepdown Rule 从入口往下展开，每一步只表达一个阶段。

### 2.1 调用方向

宿主的 `cargo xtask axloader` 负责选择配置、构建和发起受管运行。平台把启动凭证交给 `arceos::Kernel`，axloader 应用只面向运行时提供的文件、网络和交接能力。设备探测与网卡启停留在原有驱动层。

```mermaid
flowchart TD
  H[宿主按板卡租约或本地 USB 标识选定串口] --> U[U-Boot 加载 axloader 和板级 DTB 到内存]
  U --> P[someboot 和 axplat-dyn 单核启动]
  P --> R[ArceOS 初始化存储和网络]
  R --> F[axloader 读取文件并关闭句柄]
  F --> B{串口身份帧与本轮匹配}
  B -->|是| N[接收内核]
  B -->|否| X[停止发送启动指令]
  N --> V[检查 Image 并准备独立 DTB]
  V -->|v7 上传| C[完整发送 202 后关闭连接]
  V -->|会话拉取| D
  C --> D[ax_runtime 停止设备和中断]
  D --> T[AArch64 物理入口]
  T --> K[目标 someboot 启动应用]
  V -->|准备失败| E[保留首错并释放本次资源]
  E -->|删除失败事务后重建| N
```

UEFI 和 ArceOS 的网络启动共用一次请求的处理顺序。公共层先解析请求头，检查协议版本、代次、待试槽、任务编号及首错，再核对长度、摘要和已经读入的字节数，最后允许接收正文。只有 `BootJobStore` 持有清单、上传缓冲与首错。状态查询、串口授权、任务取消和启动判断均使用同一份状态。容量由目标装配提供，保留原有上限。

UEFI TCP4 在等待期间推进公告和串口，确认固件不再使用异步请求后才能释放缓冲。ArceOS 使用套接字和运行时控制台。两端在准备镜像时只借用经过校验的字节，返回的交接对象独占目标资源。发送失败时 UEFI 还要撤销已安装的固件状态，撤销失败进入复位路径。ArceOS 释放临时分配。一次提交成功之后，调用方才能消费交接对象。RISC-V 的本地装载路径不实例化 HTTP 服务。

AArch64 板卡在未设置 `axloader.fetch=` 时始终运行上述 v7 服务端路径；启用 `session` 拉取模式时，`fetch::run_pull()` 先按 `axloader.fetch=` 校验紧凑清单摘要，再通过 HTTP GET 取得 `kernel.bin` 以及清单声明的同级 `target.dtb`、`initramfs.bin`，逐项核对长度与 SHA-256，最后复用同一个 `BootJobStore` 与 `Arm64Backend` 完成准备。`session` 模式不构成 v7 入站事务，也不宣称执行了 v7 上传。

v7 控制面使用类型化能力声明：`GET /api/v1/status` 返回 `boot_capabilities`（包含 `dtb`、`max_kernel_bytes`、`entry_el`），`DeviceBootJob` 可声明可选 `dtb` 描述符，`DeviceBootStatus` 通过 `dtb_received` 反映接收进度，上传端点为 `PUT /api/v1/boot/jobs/{id}/dtb`（上限 `MAX_HTTP_BOOT_DTB_BYTES` = 2 MiB）。`default_boot_capabilities()` 仅在 `arceos-direct` 与原生 UEFI 上置 `dtb = true`，LoongArch `arceos-efi`（post-EBS）保持 `dtb = false` 并以 `409 dtb_unsupported` 拒绝携带 DTB 的清单。原生 UEFI 仅在 `ExitBootServices` 前通过 `PreparedHandoff::prepare_with_dtb()` 将校验后的 FDT 装入 `EfiACPIReclaimMemory` 下的 `FDT_TABLE_GUID`，保留既有 ACPI 表且在取消或返回时恢复原表项。

OTA 使用已有槽状态机。介质操作继续由对应环境执行，保留 UEFI 逐段写入非活动槽的方式和 LoongArch 的持久身份。AArch64 上 `ota` 为空并拒绝更新请求，无需模拟稳定槽。

### 2.2 板级资源

现有 `ax-config` 的板型标识和运行时实际发现的 DTB、PCI 设备分别决定编译组合和硬件身份。以下候选来自 Starry 两板预设及设备描述，只有观测到的硬件才能用于验收。

| 资源 | ROC-RK3568-PC | OrangePi-5-Plus |
| --- | --- | --- |
| 存储 | Rockchip SDHCI、`PARTLABEL=boot`（ext4，`axloader.file=/rk3568-firefly-roc-pc-se.dtb`） | Rockchip SDHCI、`PARTLABEL=bootfs`（VFAT，`axloader.file=/orangepiEnv.txt`） |
| 以太网 | 核实 `rockchip,rk3568-gmac` 与 `snps,dwmac-4.20a`、实际 PHY 和连线 | 复用 RK3588 PCIe 与 RTL8125，核实有链路的端口 |
| 串口 | 使用实际控制台和生效线路参数 | 使用实际控制台和生效线路参数 |

QEMU 运行配置 `boot/axloader/qemu-aarch64-http.toml` 则使用 `root=/dev/vda ro rootfstype=ext4` 与 `axloader.file=/etc/hostname`。各目标的 `root=` 与 `axloader.file=` 均以对应运行配置 TOML 为准。

RK3568 不能套用已有 Loongson DWMAC 3.70a 描述符。对照 Linux v7.1 的 `drivers/net/ethernet/stmicro/stmmac/{dwmac-rk.c,dwmac4_dma.c,dwmac4_descs.c}`，将缺少的可移植控制器能力放在 `drivers/net`，板级时钟、GRF、引脚、PHY 与资源取得归 Rockchip 平台适配。复用 `rdif-eth` 的单一队列所有者、固定 IRQ 路由、任务排空和重新使能检查。通过 `mmio-api` 与 `dma-api` 管理设备地址、非一致性缓存和描述符生命周期。停止超时保留硬件可达内存并中止交接。

## 3. 资源交接

加载期间只有一个控制任务。文件句柄、上传字节和目标物理页都有明确持有者。准备阶段可以撤销，进入终止交接后不能恢复旧任务。

### 3.1 存储与网络

板上固件看不到宿主为 USB 转串口设备分配的名称。上传 FIT 前，板池按租约解析串口，本地 `AppContext::run_prepared_uboot()` 可复用 ostool 的 USB 发现和唯一匹配。只有接线主机打开设备。后续阶段使用同一条连接，避免重新枚举时选错板或与现有租约争抢串口。

axloader 启动后，UEFI 和 ArceOS 使用相同的 `AXLOADER-SERIAL/1` 帧格式。宿主通过 `httpboot_protocol::SerialFrameDecoder` 核对完整帧。`session` 使用宿主本轮新生成的 `axloader.seed` 关联临时会话，匹配后才允许发送下载指令。AArch64 v7 使用独立于 `boot_epoch` 的 `serial_id`，宿主核对 HTTP 状态和串口记录再申请 `bound`。USB 序列号只用于定位接线，身份帧用于区分本次启动，两者均不能证明镜像来源。

复用 `ax-block`、`ax-fs-ng` 和已有分区选择，通过 `open_readonly_volume()`（`VolumeAccess::ReadOnly`）以严格只读方式访问指定文件并限长分段读取。挂载前确认不会触发介质写入或日志回放，脏 ext4 卷直接中止并报错，不做 fsck。指定文件缺失、空文件、越界或 I/O 错误单独输出 `axloader_file_error:`，不改读内存根或其他分区；诊断允许继续执行后续网络步骤，但缺少匹配的 `axloader_file_ok:` 仍判定最终失败。关闭句柄后继续网络流程，磁盘与网络结果分开记录。

`cargo xtask axloader test board` 通过 `--transport session|direct` 显式选择载荷传输方式，默认使用复用现有 `ostool-server` U-Boot 板卡租约的 `session` 模式（无需升级服务端）。宿主端支持 `--board`、`--server`、`--port`、`--board-id`、`--wait-secs`（默认 `300`）、`--board-config`、`--device-host`（仅配合 `--transport direct`）、`--device-port`（默认 `2999`），并支持自定义载荷参数 `--kernel`、`--target-dtb`、`--overlay`、`--initramfs`、`--cmdline` 与 `--success-regex`。不传 `--kernel` 时默认构建内置 `arceos-helloworld`；传入 `--kernel` 时必须同时提供 `--success-regex`，`--target-dtb`、`--overlay`、`--initramfs`、`--cmdline` 均依赖 `--kernel`，可重复的 `--overlay` 依赖 `--target-dtb` 并按给定顺序经宿主 `fdtoverlay` 合并后再发送。

在 `session` 模式下，宿主将 `kernel.bin` 以及按需声明的同级 `target.dtb`、`initramfs.bin` 暂存为 `ostool` 临时会话文件，把紧凑 `DeviceBootJob` 清单 JSON（含可选 `dtb` 与 `initramfs` 描述符）的 SHA-256 写入 RAM 中临时 U-Boot `bootargs` 的 `axloader.fetch=<64位小写十六进制>`；板端取得串口输入权后输出身份帧和 `axloader_fetch_ready`，宿主匹配本轮 `axloader.seed` 后经受管串口发送 `AXFETCH ${sessionFile:kernel.bin} <manifest-json>`。`fetch::run_pull()` 校验清单 SHA-256 后，仅允许明文 `http://` IPv4:port/path 执行 HTTP/1.1 GET（拒绝重定向、`Transfer-Encoding` 与非 `identity` `Content-Encoding`）；存在 `dtb` 或 `initramfs` 时，通过 `sibling_url()` 严格将末尾 `/kernel.bin` 替换为 `/target.dtb` 或 `/initramfs.bin`。逐项核对 `Content-Length` 与 SHA-256 后交由同一 `BootJobStore` 与 `Arm64Backend` 准备交接，输出 `axloader_fetch_ok: bytes=... sha256=...`（失败输出 `axloader_fetch_error: ...` 并中止）。

未传入 `axloader.fetch=` 的设备始终进入 v7 服务端模式；显式传入 `--transport direct` 时要求宿主可路由到实验板 IP（可配合 `--device-host` 覆盖），经 HTTP v7 上传内核与可选 `target.dtb`、`initramfs`。v7 使用 `ax-net` 与实际可达的 IPv4 接口，MAC、广播源与监听地址来自同一接口；缺少可靠启动熵时由宿主通过本轮临时 `axloader.seed=` 注入一次性随机值，不持久化。沿用 UDP 2998 公告、TCP 2999、实际串口身份和显式 `bound` 授权，并输出 `network_ready: arch=aarch64 mac=... ip=... port=2999 epoch=...`。

沿用 v7 的版本、epoch、绑定、长度、摘要、取消和首错检查，只在可信实验网使用，摘要仅证明传输一致。主机不指定装载地址、入口或架构。内置 `arceos-helloworld` 载荷的命令行由 `payload_cmdline()` 按白名单仅保留 `console=`、`earlycon=` 与本轮 `axloader.run_id=`，不会透传装载器的 `root=`、`axloader.seed=`、`axloader.fetch=` 或 `irqchip.gicv3_nolpi=1`。自定义 `--kernel` 传入 `--cmdline` 时原样透传（不注入 `console=` 或 `axloader.run_id=`）。

### 3.2 内存与处理器

AArch64 直接交接按 [Linux AArch64 启动规范第 2、4 节](https://docs.kernel.org/arch/arm64/booting.html) 和 [someboot Image 头](../../boot/someboot/src/arch/aarch64/head.rs) 执行，仅接受未压缩、小端、4 KiB 或未指定页大小、置位 `FLAG_PHYS_PLACEMENT_ANY`（bit 3）且可重定位的标准 `Image`。`boot/axloader/src/arm64_image.rs` 与宿主 `payload.rs` 检查魔数 `ARM\x64`、非零入口指令（`code0`/`code1`）、非零 `image_size >= file_len`、4 KiB 对齐且小于 2 MiB 的 `text_offset` 以及所有地址运算溢出；拒绝 ELF 与 gzip 压缩载荷，内核上限为 `MAX_ARM64_KERNEL_BYTES`（128 MiB）。不满足上述约束的外部镜像在准备阶段直接拒绝。

`boot/axloader/src/arm64.rs` 使用 `ax-alloc` 的 `PageRequest` 与 `OwnedPages` 申请连续物理页，按 2 MiB 对齐基址加 `text_offset` 放置内核并覆盖 BSS 与启动栈，禁止写入固定空闲地址。可选 `initramfs` 与内核须共享同一 1 GiB 对齐、至多 32 GiB 的窗口（`kernel_initrd_allocation_windows()`）；输出根 `#address-cells == 1` 时进一步限制在 4 GiB 以下。输出 DTB 按 8 字节对齐且不超过 `MAX_DTB_SIZE`（2 MiB），实时源 DTB 不超过 `MAX_SOURCE_DTB_SIZE`（16 MiB）。内核、归档、DTB、跳板与过渡页表必须两两不重叠，且避开实时源 DTB、`memreserve`、`/reserved-memory`、平台非空闲区以及运行时执行快照范围。

`boot/axloader/src/arm64/dtb.rs` 与 `dtb/parse.rs` 负责源/目标 DTB 校验与合并。未传自定义 `--target-dtb` 时直接克隆实时固件树；传入显式目标 DTB 时，先要求 `totalsize` 与缓冲长度一致、显式根 `#address-cells`/`#size-cells`（1 或 2）、无重复关键节点/属性，且根 `compatible` 首项与实时板卡完全一致（`check_board_compatible()`）。随后合入 `memreserve`、按目标根单元宽度重编码实时 `/memory` 节点、合并 `/reserved-memory` 与 `/psci`，最后重建 `/chosen`（清除旧 `bootargs`、`linux,initrd-*`、`rng-seed`、`kaslr-seed`、`axloader,*`、`linux,uefi-*`，在目标缺少 `stdout-path` 且实时路径有效时继承，仅在有归档时写入起止物理地址）并重新执行结构与保留区校验。

对 `/reserved-memory` 中的零长度固件占位符，`parse.rs` 会剔除长度为 0 的 `reg` 元组，使其解析为 `reg_ranges: None`：实时树中的空占位符（既无非零 `reg` 也无 `size`）不会被误导入或误保留；静态目标树中全部 `reg` 为零长度且 `no-map`/`reusable` 属性一致的占位符节点会保留其目标 phandle，仅在存在对应实时保留区时填入实时 `reg` 地址，绝不覆盖目标树中的真实分配。若实时与目标保留区在 `no-map` 上冲突，或目标树禁用了实时 `/reserved-memory` 或 `/psci` 节点，准备阶段直接中止。

两块 Rockchip 板的装载器配置 `board-orangepi-5-plus.toml` 与 `board-roc-rk3568-pc.toml` 均仅在装载器阶段传入 `irqchip.gicv3_nolpi=1`。该参数确保 GICv3 LPI 在装载器运行期保持未初始化，避免其引用的内存表在交接后成为悬空引用，干扰目标内核初始化中断控制器；该参数不会由 `payload_cmdline()` 透传给第二内核。平台固件与 EL3 须满足基本前提：初始化 `CNTFRQ_EL0`（`arm64.rs` 拒绝 `0`），维持与合并后 `/psci` 节点一致的 PSCI 方法与兼容性；运行在 EL1 时，高异常级还须允许 EL1 按组和路执行缓存维护（例如保持 `HCR_EL2.TSW` 清零）。

只有在 `ax_runtime::handoff::supported()` 与全部装载检查通过后才回复 `202`（v7 模式）或继续交接（`session` 模式）。`202` 写失败会丢弃本次准备并保留 ready 事务；成功后关闭连接、监听器和所有生产者，由 [运行时终止流程](../../components/runtime/ax-runtime/src/handoff.rs) 完成设备与 IRQ 收尾。停稳后，`arm64.rs` 将内核、归档、DTB 和跳板清理并失效到 PoC，将过渡页表清理到 PoC，再调用 [EL1/EL2 跳板](../../components/arch/ax-cpu/src/arch/aarch64/boot.rs)。两个异常级均要求 4 级 4 KiB 分页（`va_bits` 在 `40..=48`）、`MAIR` 槽 1 为 `0xff`（Normal Write-Back RW-alloc）及全局 RO+X Normal 叶表项；EL1（`qemu-aarch64`）要求 `TCR_EL1.EPD0 == 0` 并安装恒等 `TTBR0_EL1` 跳板，非 VHE EL2（两块 Rockchip 板 `direct-el2`）要求 `HCR_EL2.E2H == 0` 并同时映射当前虚拟地址上的切换存根与物理恒等跳板。

跳板在屏蔽 DAIF 后关闭定时器比较器（`CNTP_CTL_EL0`、`CNTV_CTL_EL0`；EL2 同时关闭 `CNTHP_CTL_EL2`、打开 `CNTHCTL_EL2.{EL1PCEN,EL1PCTEN}`、清零 `CNTVOFF_EL2` 并清除二阶段与虚拟化陷入：`HCR_EL2 = RW`、`VTTBR_EL2 = 0`、`HSTR_EL2 = 0`、`CPTR_EL2 = 0x33ff`、`MDCR_EL2 &= 0x1f`），清除 `SCTLR_EL{1,2}.{M,C,I}`，仅使用寄存器按层、组和路清理并失效直到 `CLIDR_EL1.LoC` 的所有数据与统一缓存（支持标准与 `FEAT_CCIDX` `CCSIDR_EL1`），重置 `CSSELR_EL1`，执行 `ic iallu` 与 TLB 失效（EL1 为 `vmalle1`，EL2 为 `alle2` + `alle1`），以 `x0 = dtb_pa`、`x1..x3 = 0` 跳转至内核物理入口。该路径限定为单核独占缓存层次、所有设备与 DMA 已停稳的环境；目标随后由自身入口建立栈与页表。

### 3.3 启动寄存器与固件边界

以 [Linux AArch64 启动协议](https://docs.kernel.org/arch/arm64/booting.html) 为交接契约。装载器只配置当前异常级有权访问的寄存器。它不通过临时降级来选择操作系统。两块真板由 U-Boot 交给非安全 EL2，QEMU 的 EL1 预设不用于验证虚拟化内核。

| 检查位置 | 责任与失败行为 |
| --- | --- |
| 镜像准备 | 检查当前 EL、翻译几何、非零计数器频率和 GIC。GICv3 在 EL2 要求 `ICC_SRE_EL2.{SRE,Enable}` 已置位。读取所有重分发器的 `GICR_CTLR.EnableLPIs`，若有活动 LPI，拒绝交接。 |
| 设备停稳后 | 清理目标缓冲和过渡页表，在恒等映射上关闭地址转换与缓存，完成缓存和 TLB 维护。使用同一 EL 的直接分支，保留目标自己初始化的权利。 |
| 内核物理入口 | 可用裸 Image 在建栈前读取 `CurrentEL`、`DAIF`、`SCTLR_ELx`、`CNTFRQ_EL0` 和启动参数。EL2 下还可读回 `HCR_EL2.VM`、`CNTVOFF_EL2`、`CNTHCTL_EL2` 与 `ICC_SRE_EL2`。检查 `x0` 的对齐和 FDT 魔数，并验证 `x1 | x2 | x3 == 0`。 |
| 固件与次级核 | EL3 负责安全状态、`SCR_EL3.HCE`、跨核一致的 FIQ 路由、GIC 系统寄存器访问和平台扩展配置。固件还需保证计数器、缓存一致性域及 PSCI 启动条件。EL2 无法证明所有 EL3 寄存器的值，需另查固件及目标内核各核上线记录。 |

### 3.4 服务端与依赖

宿主和装载器统一使用 crates.io 的 `httpboot-protocol 0.7.0`，线上协议仍为 v7。`axbuild` 使用 `ostool 0.34.0` 和 `ostool-service 0.2.0`。会话下载和直连上传使用同一个 `DeviceBootJob` 构造函数。旧设备可以省略能力声明和 DTB 接收标记。任务显式请求 DTB 时，宿主要求设备声明支持并明确回报接收状态，避免把旧版的默认值当作收到目标设备树的证据。

[ostool-server 0.11.3](https://github.com/drivercraft/ostool/releases/tag/ostool-server-v0.11.3) 支持向登记为 `httpboot` 的设备推送独立的启动资源。临时加载阶段两板仍登记为 `uboot`，使用同一租约的 `/share/sessions/` 文件服务。两种方式都不要求目标内核识别服务端协议。

## 4. 验证与回退

按共享控制面、AArch64 交接、板级适配、联调的顺序组织提交。启动边界、DMA 和不可返回路径属于高风险改动，合入前需要相应领域审查。保留现有 UEFI 目标与测试入口，不修改已有板卡任务的默认行为。

### 4.1 失败判定

项目入口执行宿主测试和定向 Clippy。用 QEMU 验证畸形头、长度或地址溢出、旧代次、坏摘要及提交失败后的重试，成功路径由真实目标内核确认参数。复用已有 v7 和启动测试，只为不同固件入口及不可返回的交接增加启动批次。共享逻辑还要回归原有调用方。

### 4.2 实板证据

两板分别保留构建配置、产物摘要、租约运行记录、只读文件证明（`axloader_file_ok:`）、传输证明（`session` 为 `axloader_fetch_ok:`，`direct` 为与 HTTP v7 一致的 `network_ready:` 与 `epoch`）、有序交接标记（`ready_to_handoff`、`runtime_handoff_devices_stopped`）以及第二内核结果（默认载荷为含本轮 `axloader.run_id=` 的 `HOST_CMDLINE:` 与 `Hello, world!`，自定义 `--kernel` 为在 `runtime_handoff_devices_stopped` 之后匹配的 `--success-regex`）。实际验证结果归入对应拉取请求，本文不宣称未验证目标已通过。清理只释放本次作业和租约，板上无待回滚文件或环境变量，板载 U-Boot 与启动顺序保持原样。
