# axloader 共享启动流程与 Rockchip 内存启动

## 1. 两段启动

第一段沿用板上的 U-Boot 和现有板卡服务。宿主按当前租约发送 axloader 和该板的设备树，U-Boot 在 RAM 中执行 axloader。第二段由 axloader 读文件、通过网络取得内核、检查装载范围，再让目标内核接管。板卡释放后，下一次仍能走原启动流程。

### 1.1 本次验收

首批板型为 ROC-RK3568-PC 和 OrangePi-5-Plus。两板保持板载 U-Boot 不变，仅在内存中设置临时 U-Boot 变量并把 FIT 装入 RAM，不持久化环境变量，也不执行 fsck。每块板须在同一租约中依次留下文件、网络传输和第二内核三段证据：先由 axloader 通过 `open_readonly_volume()` 以严格只读方式打开板卡 TOML 指定的普通文件（遇到脏 ext4 卷直接中止，不回放日志、不写盘），输出分区、路径、长度与摘要；再按显式传输模式（`--transport session` 默认，或 `--transport direct` 走 v7）完成内核取得与校验；最后由第二内核输出带本轮 `axloader.run_id=` 的 `HOST_CMDLINE:` 与 `Hello, world!`。仅设备枚举、获得 IP、返回 HTTP 202 或打印跳转地址都不能判定通过。

本次以网络传送目标内核、文件系统独立读通为最小闭环。板上不预装内核文件，不落盘缓存上传内容，不改 U-Boot 环境或启动顺序，不写 A/B 槽。安装、升级、断电恢复和持久启动策略单独设计。保留已有 UEFI 与 LoongArch 路径，首批目标采用项目构建的 ArceOS AArch64 Image。需要 EL2 的 Axvisor 和任意外部二进制的兼容性另行验证。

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
| x86_64、LoongArch 原生装载器 | UEFI | HTTP | ELF，固件服务仍可用 |
| RISC-V 本地装载器 | UEFI | ESP | ELF，内核从同一介质读可选参数和归档 |
| LoongArch ArceOS 装载器 | ArceOS | HTTP | 固定位置 ELF，继承 EFI 状态 |
| RK3568、RK3588 内存装载器 | ArceOS | HTTP | ARM64 Image，直接传递 DTB |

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

AArch64 板卡测试在未设置 `axloader.fetch=` 时始终运行上述 v7 服务端路径；启用 `session` 拉取模式时，`fetch::run_pull()` 先按 `axloader.fetch=` 校验清单摘要，再通过 HTTP GET 取得内核并校验长度与 SHA-256，最后复用同一个 `BootJobStore` 与 `Arm64Backend` 完成准备，不接受 `initramfs`，也不宣称执行了 v7 入站事务或 v7 上传。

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

`cargo xtask axloader test board` 通过 `--transport session|direct` 显式选择内核传输方式，默认使用面向 `ostool` 私有子网的 `session` 模式。在 `session` 模式下，宿主将实际内核暂存为 `ostool` 临时会话文件 `kernel.bin`，把紧凑 `DeviceBootJob` 清单 JSON（`initramfs` 固定为 `None`）的 SHA-256 通过 RAM 中临时 U-Boot `bootargs` 的 `axloader.fetch=<64位小写十六进制>` 传入；板端在取得串口输入权后输出身份帧和 `axloader_fetch_ready`，宿主匹配本轮身份后通过受管串口发送 `AXFETCH ${sessionFile:kernel.bin} <manifest-json>`。`fetch::run_pull()` 先核对清单 SHA-256 与 `axloader.fetch=` 一致，再仅允许明文 `http://` IPv4:port/path 执行 HTTP GET（拒绝重定向、`Transfer-Encoding` 与非 `identity` `Content-Encoding`），核对 `Content-Length` 与 SHA-256，最后交由同一 `BootJobStore` 与 `Arm64Backend` 准备交接并输出 `axloader_fetch_ok: bytes=... sha256=...`（失败输出 `axloader_fetch_error: ...` 并中止）。`session` 不是 v7 入站任务，也不声称完成了 v7 上传。

未传入 `axloader.fetch=` 的设备始终进入 v7 服务端模式；显式传入 `--transport direct` 时要求宿主网络可达实验板 IP，并支持可选 `initramfs`（`--device-host` 仅允许配合 `direct` 使用）。v7 使用 `ax-net` 与实际可达的 IPv4 接口，MAC、广播源与监听地址来自同一接口；每次运行生成新代次，缺少可靠启动熵时由宿主通过本轮临时 `axloader.seed=` 注入一次性随机值，不持久化。沿用 UDP 2998 公告、TCP 2999、实际串口身份和显式 `direct` 或 `bound` 授权，并输出 `network_ready: arch=aarch64 mac=... ip=... port=2999 epoch=...`。

沿用 v7 的版本、epoch、绑定、长度、摘要、取消和首错检查。只在可信实验网使用，摘要只能证明传输一致。主机不指定地址、入口或架构。板端固定接收未压缩 AArch64 Image、v7 模式下可选 `initramfs` 与命令行，拒绝错误格式。传递给第二内核的命令行由 `payload_cmdline()` 按白名单仅保留 `console=`、`earlycon=` 与本轮 `axloader.run_id=`，不传递装载器的 `root=`、`axloader.seed=` 或 `axloader.fetch=`。

### 3.2 内存与处理器

按 [someboot 的 Image 头](../../boot/someboot/src/arch/aarch64/head.rs) 解析小端字段，检查魔数、标志、文件长度、非零 `image_size`、`text_offset` 和每次地址运算。装载范围覆盖 BSS 和启动栈。用 `ax-alloc` 的 `PageRequest` 与 `OwnedPages` 申请连续物理页，满足 2 MiB 基址与偏移关系，禁止写固定空闲地址。单独持有归档、设备树和交接代码页，核对边界、保留区与不重叠条件。分配失败显式拒绝，事务取消释放所有临时页。

用项目 FDT 组件复制当前硬件树，保留内存保留表、设备关系和 CPU 拓扑。重建 `/chosen/bootargs`，清理旧 initrd 和装载器专用参数，有归档才写新起止物理地址。新 DTB 按 8 字节对齐、大小不超过 2 MiB。检查 initrd 和内核位于架构允许的共同窗口。旧树保持原样，准备失败可以重试。

在 `ax_runtime::handoff::supported()` 与所有装载检查通过后才回复 202。回复写失败丢弃本次准备，保留 ready 事务。成功后关闭流、监听器和所有生产者，由 [运行时终止流程](../../components/runtime/ax-runtime/src/handoff.rs) 完成文件系统、块设备、网络、串口及 IRQ 收尾。停稳失败走现有终止错误路径，禁止跳内核。最后在受控的恒等映射中完成缓存同步、屏蔽中断、关闭对应异常级的 MMU，使用物理地址跳转，`x0` 指向 DTB，`x1..x3` 清零。此阶段不分配、不访问旧栈、不再回到运行时。目标由自己的 [kernel_entry](../../boot/someboot/src/arch/aarch64/entry.rs) 建立栈与新页表。

第二个内核在打开缓存前就会复用第一阶段的早期内存，包括页表、启动栈和每 CPU 数据区。仅清理目标镜像和 DTB 无法排除旧脏行回写。最后的 [EL1 跳板](../../components/arch/ax-cpu/src/arch/aarch64/boot.rs) 在禁止缓存填充后，按层、组和路清理并失效数据缓存，再同步指令缓存与 TLB。此时只使用寄存器。入口限定为单核独占缓存层次、设备已停稳且更高异常级允许 EL1 执行该维护指令的环境。

## 4. 验证与回退

按共享控制面、AArch64 交接、板级适配、联调的顺序组织提交。启动边界、DMA 和不可返回路径属于高风险改动，合入前需要相应领域审查。保留现有 UEFI 目标与测试入口，不修改已有板卡任务的默认行为。

### 4.1 失败判定

项目入口执行宿主测试和定向 Clippy。用 QEMU 验证畸形头、长度或地址溢出、旧代次、坏摘要及提交失败后的重试，成功路径由真实目标内核确认参数。复用已有 v7 和启动测试，只为不同固件入口及不可返回的交接增加启动批次。共享逻辑还要回归原有调用方。

### 4.2 实板证据

两板分别保留构建配置、产物摘要、租约运行记录、只读文件证明（`axloader_file_ok:`）、传输证明（`session` 为 `axloader_fetch_ok:`，`direct` 为与 HTTP v7 一致的 `network_ready:` 与 `epoch`）、有序交接标记（`ready_to_handoff`、`runtime_handoff_devices_stopped`）以及第二内核输出（含本轮 `axloader.run_id=` 的 `HOST_CMDLINE:` 与 `Hello, world!`）。实际验证结果归入对应拉取请求，本文不宣称未验证目标已通过。清理只释放本次作业和租约，板上无待回滚文件或环境变量，板载 U-Boot 与启动顺序保持原样。
