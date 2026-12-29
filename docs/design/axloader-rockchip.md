# RK3568 与 RK3588 的内存版 axloader

## 1. 两段启动

第一段沿用板上的 U-Boot 和现有板卡服务。宿主按当前租约发送 axloader 和该板的设备树，U-Boot 在 RAM 中执行 axloader。第二段由 axloader 读文件、通过网络取得内核、检查装载范围，再让目标内核接管。板卡释放后，下一次仍能走原启动流程。

### 1.1 本次验收

首批板型为 ROC-RK3568-PC 和 OrangePi-5-Plus。每块板要在同一租约中留下三份互相对应的证据。先由 axloader 从实际 eMMC 的 ext4 分区只读打开指定的已有普通文件，报告分区、路径、长度与摘要。再用板上网卡实际收完 v7 事务。最后由第二个内核输出自身的应用结果，核对本次传入的参数。只有设备枚举、获得 IP、收到 HTTP 202 或打印跳转地址都不能判定通过。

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

两个型号使用同一条业务流程。板级选择只改变驱动装配、启动参数和验证资源。代码按 Stepdown Rule 从入口往下展开，主函数每一步只表达一个阶段，寄存器、HTTP 字段和内存写入留在各自模块。

### 2.1 调用方向

宿主的 `cargo xtask axloader` 负责选择配置、构建和发起受管运行。平台把启动凭证交给 `arceos::Kernel`，axloader 应用只面向运行时提供的文件、网络和交接能力。设备探测与网卡启停留在原有驱动层。

```mermaid
flowchart TD
  U[U-Boot 提交 axloader 和板级 DTB] --> P[someboot 和 axplat-dyn 单核启动]
  P --> R[ArceOS 初始化存储和网络]
  R --> F[axloader 读取文件并关闭句柄]
  F --> N[v7 接收内核和可选归档]
  N --> V[检查 Image 并准备独立 DTB]
  V --> C[完整发送 202 后关闭连接]
  C --> D[ax_runtime 停止设备和中断]
  D --> T[AArch64 物理入口]
  T --> K[目标 someboot 启动应用]
  V -->|准备失败| E[保留首错并释放本次资源]
  E -->|删除失败事务后重建| N
```

[现有 ArceOS 前端](../../boot/axloader/src/axstd_loader/mod.rs) 内的连接处理、串口绑定和任务状态应跨目标共用。将 LoongArch 的稳定槽、EFI 交接与固定地址放回它自己的后端。编译期只在模块入口选择装配。保持 `BootJobStore` 为接收状态的唯一所有者，复用 `http_control` 的路由、错误和提交判断。AArch64 上 `ota` 为空并明确拒绝更新请求，无需模拟稳定槽。

### 2.2 板级资源

现有 `ax-config` 的板型标识和运行时实际发现的 DTB、PCI 设备分别决定编译组合和硬件身份。以下候选来自 Starry 两板预设及设备描述，只有观测到的硬件才能用于验收。

| 资源 | ROC-RK3568-PC | OrangePi-5-Plus |
| --- | --- | --- |
| 存储 | Rockchip SDHCI、优先按 PARTLABEL=rootfs 解析 | Rockchip SDHCI、按该板现有 eMMC 分区配置解析 |
| 以太网 | 核实 `rockchip,rk3568-gmac` 与 `snps,dwmac-4.20a`、实际 PHY 和连线 | 复用 RK3588 PCIe 与 RTL8125，核实有链路的端口 |
| 串口 | 使用实际控制台和生效线路参数 | 使用实际控制台和生效线路参数 |

RK3568 不能套用已有 Loongson DWMAC 3.70a 描述符。对照 Linux v7.1 的 `drivers/net/ethernet/stmicro/stmmac/{dwmac-rk.c,dwmac4_dma.c,dwmac4_descs.c}`，将缺少的可移植控制器能力放在 `drivers/net`，板级时钟、GRF、引脚、PHY 与资源取得归 Rockchip 平台适配。复用 `rdif-eth` 的单一队列所有者、固定 IRQ 路由、任务排空和重新使能检查。通过 `mmio-api` 与 `dma-api` 管理设备地址、非一致性缓存和描述符生命周期。停止超时保留硬件可达内存并中止交接。

## 3. 资源交接

加载期间只有一个控制任务。文件句柄、上传字节和目标物理页都有明确持有者。准备阶段可以撤销，进入终止交接后不能恢复旧任务。

### 3.1 存储与网络

复用 `ax-block`、`ax-fs-ng` 和已有分区选择，以只读方式访问指定文件，限长分段读取。挂载前确认不会触发介质写入或日志回放，不能安全读取时报告原因。指定文件缺失、空文件、越界或 I/O 错误单独计为失败，不得改读内存根或其他分区来通过验收。关闭句柄后继续网络诊断，磁盘与网络结果分开记录。

使用 `ax-net` 和实际可达的 IPv4 接口，DHCP 或显式配置由现有网络策略提供。MAC、广播源与监听地址来自同一接口。每次运行生成新代次，缺少可靠启动熵时由宿主为该次临时引导注入一次性随机值，不持久化。沿用 UDP 2998 公告、TCP 2999、实际串口身份和显式 direct 或 bound 授权。测试不抢占租约正在使用的串口。对端必须能到达实验板 IP，远程串口服务本身不证明该路由可用。

沿用 v7 的版本、epoch、绑定、长度、摘要、取消和首错检查。只在可信实验网使用，摘要只能证明传输一致。主机不指定地址、入口或架构。板端固定接收未压缩 AArch64 Image、可选 initramfs 与命令行。拒绝错误格式，不回退到任意字节入口。禁止把上传的命令行作为装载器配置或板上路径执行。

### 3.2 内存与处理器

按 [someboot 的 Image 头](../../boot/someboot/src/arch/aarch64/head.rs) 解析小端字段，检查魔数、标志、文件长度、非零 `image_size`、`text_offset` 和每次地址运算。装载范围覆盖 BSS 和启动栈。用 `ax-alloc` 的 `PageRequest` 与 `OwnedPages` 申请连续物理页，满足 2 MiB 基址与偏移关系，禁止写固定空闲地址。单独持有归档、设备树和交接代码页，核对边界、保留区与不重叠条件。分配失败显式拒绝，事务取消释放所有临时页。

用项目 FDT 组件复制当前硬件树，保留内存保留表、设备关系和 CPU 拓扑。重建 `/chosen/bootargs`，清理旧 initrd 和装载器专用参数，有归档才写新起止物理地址。新 DTB 按 8 字节对齐、大小不超过 2 MiB。检查 initrd 和内核位于架构允许的共同窗口。旧树保持原样，准备失败可以重试。

在 `ax_runtime::handoff::supported()` 与所有装载检查通过后才回复 202。回复写失败丢弃本次准备，保留 ready 事务。成功后关闭流、监听器和所有生产者，由 [运行时终止流程](../../components/runtime/ax-runtime/src/handoff.rs) 完成文件系统、块设备、网络、串口及 IRQ 收尾。停稳失败走现有终止错误路径，禁止跳内核。最后在受控的恒等映射中完成缓存同步、屏蔽中断、关闭对应异常级的 MMU，使用物理地址跳转，`x0` 指向 DTB，`x1..x3` 清零。此阶段不分配、不访问旧栈、不再回到运行时。目标由自己的 [kernel_entry](../../boot/someboot/src/arch/aarch64/entry.rs) 建立栈与新页表。

## 4. 验证与回退

按共享控制面、AArch64 交接、板级适配、联调的顺序组织提交。启动边界、DMA 和不可返回路径属于高风险改动，合入前需要相应领域审查。保留现有 UEFI 目标与测试入口，不修改已有板卡任务的默认行为。

### 4.1 失败判定

项目入口执行宿主测试和定向 Clippy。用 QEMU 验证畸形头、长度或地址溢出、旧代次、坏摘要及提交失败后的重试，成功路径由真实目标内核确认参数。复用已有 v7 和启动测试，只为不同固件入口及不可返回的交接增加启动批次。共享逻辑还要回归原有调用方。

### 4.2 实板证据

两板分别保留构建配置、产物摘要、租约运行记录、只读文件证明、网卡身份、上传字节数、交接阶段和目标输出。记录镜像大小、等待网络及交接耗时供后续比较，首版不宣称性能提升。清理只释放本次作业和租约。板卡排队、设备未停稳或网络不可达均应单独报告。撤销本次运行后仍使用原有板载引导，没有待回滚的板上文件或环境变量。
